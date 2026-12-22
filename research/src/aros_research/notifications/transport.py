"""SMTP and HTTP delivery with explicit acknowledgements and bounded I/O."""
from email.message import EmailMessage
from email.policy import SMTP as SMTP_POLICY
from email.utils import format_datetime
from http.client import HTTPException
import errno
import base64
import json
import os
import smtplib
import socket
import ssl
from urllib.error import HTTPError, URLError
from urllib.parse import quote, urlsplit
from urllib.request import Request

from ..network import open_request
from ..client import HarnessError, NetworkError
from .config import CredentialError, credential

TIMEOUT_SECONDS = 5


class DeliveryFailure(Exception):
    def __init__(self, code, message, *, retryable=False, uncertain=False):
        super().__init__(message)
        self.detail = {"code": code, "message": message}
        self.retryable, self.uncertain = retryable, uncertain


def _body(notice):
    body = notice["preview"] + "\n\nSession: " + notice["session_id"]
    if notice.get("decision_id"):
        if notice.get("active_number"):
            body += f"\nDecision #{notice['active_number']}"
        body += "\nReply through the original Session to continue this decision."
    else:
        body += "\nOpen the original Session to read the full message and reply."
    origin = os.environ.get("AROS_NOTIFICATION_PUBLIC_ORIGIN", "").rstrip("/")
    if origin:
        parsed = urlsplit(origin)
        if parsed.scheme in {"http", "https"} and parsed.netloc and not parsed.username and not parsed.password:
            body += "\n" + origin + "/#/session/" + quote(notice["session_id"], safe="")
    return body


def send(settings, notice, delivery_id, *, resolver=None, gateway=None):
    config = settings["config"]
    ref = config.get("credential_ref")
    try:
        secret = (resolver or credential)(ref) if ref else None
    except CredentialError as error:
        raise DeliveryFailure("credential_unavailable", str(error)) from None
    if secret is not None and (not isinstance(secret, str) or not secret or any(c in secret for c in "\r\n\x00")):
        raise DeliveryFailure("credential_invalid", "Notification credential has an invalid format")
    if settings["kind"] == "smtp":
        _smtp(config, notice, delivery_id, secret, gateway=gateway)
    else:
        _webhook(config, notice, delivery_id, secret, gateway=gateway)


def _smtp(config, notice, delivery_id, secret, *, gateway=None):
    from datetime import datetime, timezone
    message = EmailMessage(policy=SMTP_POLICY)
    message["Subject"] = notice["title"]
    message["From"], message["To"] = config["from_address"], config["to_address"]
    message["Message-ID"] = f"<{delivery_id}@notifications.agentic-research-os>"
    message["Date"] = format_datetime(datetime.fromisoformat(notice["created_at"]).astimezone(timezone.utc))
    message.set_content(_body(notice))
    if gateway is not None:
        request = {key: config[key] for key in ("host", "port", "tls", "from_address", "to_address")}
        request.update(username=config.get("username"), secret=secret,
                       message_base64=base64.b64encode(message.as_bytes()).decode("ascii"))
        try:
            result = gateway.send_smtp(request)
        except HarnessError as error:
            raise DeliveryFailure(error.error["code"], error.error["message"],
                                  uncertain=error.status >= 500 and error.status != 501) from None
        except (OSError, HTTPException):
            raise DeliveryFailure("smtp_worker", "SMTP delivery acknowledgement was not received", uncertain=True) from None
        if result.get("error"):
            raise DeliveryFailure(result["error"]["code"], result["error"]["message"],
                                  retryable=result.get("retryable", False), uncertain=result.get("uncertain", False))
        if result.get("delivered") is not True:
            raise DeliveryFailure("smtp_worker", "SMTP worker returned no delivery acknowledgement", uncertain=True)
        return
    _send_smtp(config, message.as_bytes(), secret)


def _send_smtp(config, message, secret):
    client, in_data = None, False
    try:
        if config["tls"] == "tls":
            client = smtplib.SMTP_SSL(config["host"], config["port"], timeout=TIMEOUT_SECONDS,
                                      context=ssl.create_default_context())
        else:
            client = smtplib.SMTP(config["host"], config["port"], timeout=TIMEOUT_SECONDS)
        client.ehlo_or_helo_if_needed()
        if config["tls"] == "starttls":
            client.starttls(context=ssl.create_default_context())
            client.ehlo()
        if secret:
            client.login(config["username"], secret)
        for operation, address in ((client.mail, config["from_address"]), (client.rcpt, config["to_address"])):
            code, _ = operation(address)
            if code not in {250, 251}:
                raise smtplib.SMTPResponseException(code, b"Envelope rejected")
        in_data = True
        code, _ = client.data(message)
        if code != 250:
            raise smtplib.SMTPResponseException(code, b"Message rejected")
    except smtplib.SMTPResponseException as error:
        raise DeliveryFailure("smtp_rejected", f"SMTP server rejected delivery with status {error.smtp_code}",
                              retryable=400 <= error.smtp_code < 500) from None
    except (smtplib.SMTPNotSupportedError, ssl.SSLCertVerificationError):
        raise DeliveryFailure("smtp_configuration", "SMTP authentication or TLS configuration is not supported") from None
    except (OSError, smtplib.SMTPServerDisconnected):
        raise DeliveryFailure("smtp_connection", "SMTP connection ended before delivery could be confirmed",
                              retryable=not in_data, uncertain=in_data) from None
    except smtplib.SMTPException:
        raise DeliveryFailure("smtp_protocol", "SMTP server could not complete the configured delivery",
                              uncertain=in_data) from None
    finally:
        if client is not None:
            client.close()


def _webhook(config, notice, delivery_id, secret, *, gateway=None):
    body = json.dumps({"schema": "research-notification.v1", "delivery_id": delivery_id,
                       "notification": notice}, ensure_ascii=False, separators=(",", ":")).encode()
    headers = {"Content-Type": "application/json", "Idempotency-Key": delivery_id,
               "User-Agent": "Agentic-Research-OS-notifications/1"}
    if secret:
        headers["Authorization"] = "Bearer " + secret
    request = Request(config["url"], data=body, headers=headers, method="POST")
    try:
        with open_request(request, timeout=TIMEOUT_SECONDS, gateway=gateway) as response:
            if not 200 <= response.status < 300:
                raise DeliveryFailure("webhook_rejected", f"Webhook returned status {response.status}")
    except NetworkError as error:
        if error.code == "network_destination_unassigned":
            raise DeliveryFailure(error.code, "Notification destination is not assigned to this account") from None
        raise DeliveryFailure("webhook_connection", "Webhook delivery acknowledgement was not received", uncertain=True) from None
    except HTTPError as error:
        status = error.code
        error.close()
        raise DeliveryFailure("webhook_rejected", f"Webhook returned status {status}",
                              retryable=status in {408, 429} or 500 <= status < 600) from None
    except URLError as error:
        reason = error.reason
        if isinstance(reason, ssl.SSLCertVerificationError):
            raise DeliveryFailure("webhook_tls", "Webhook TLS certificate could not be verified") from None
        unsent = isinstance(reason, (socket.gaierror, ConnectionRefusedError)) or getattr(reason, "errno", None) in {
            errno.ENETUNREACH, errno.EHOSTUNREACH, errno.ECONNREFUSED}
        raise DeliveryFailure("webhook_connection", "Webhook delivery acknowledgement was not received",
                              retryable=unsent, uncertain=not unsent) from None
    except (OSError, TimeoutError, HTTPException):
        raise DeliveryFailure("webhook_connection", "Webhook delivery acknowledgement was not received", uncertain=True) from None
