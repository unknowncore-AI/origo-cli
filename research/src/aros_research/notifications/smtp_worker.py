import base64
import json
import sys
from email.message import EmailMessage
from email.policy import SMTP
from email.utils import formatdate, make_msgid

from .transport import DeliveryFailure, _send_smtp


def main():
    request = json.loads(sys.stdin.readline())
    try:
        if "message_base64" in request:
            message = base64.b64decode(request["message_base64"], validate=True)
        else:
            mail = EmailMessage(policy=SMTP)
            mail["Subject"] = request["subject"]
            mail["From"], mail["To"] = request["from_address"], request["to_address"]
            mail["Date"], mail["Message-ID"] = formatdate(localtime=False), make_msgid()
            mail.set_content(request["text"])
            message = mail.as_bytes()
        _send_smtp(request, message, request.get("secret"))
        result = {"delivered": True}
    except DeliveryFailure as error:
        result = {"error": error.detail, "retryable": error.retryable, "uncertain": error.uncertain}
    print(json.dumps(result, ensure_ascii=False))


if __name__ == "__main__":
    main()
