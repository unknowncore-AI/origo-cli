from urllib.request import HTTPRedirectHandler, build_opener


class _NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def open_request(request, *, timeout, gateway=None):
    if gateway is not None:
        return gateway.open_http(request, timeout=timeout)
    return build_opener(_NoRedirect()).open(request, timeout=timeout)
