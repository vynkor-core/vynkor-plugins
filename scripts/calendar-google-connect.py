#!/usr/bin/env python3
"""Connect a Google OAuth Desktop client and provision the calendar vault."""

import argparse
import base64
import hashlib
import hmac
import json
import os
import secrets
import shutil
import subprocess
import sys
import time
import webbrowser
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from urllib.error import HTTPError
from urllib.parse import parse_qs, urlencode, urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener


AUTHORIZE = "https://accounts.google.com/o/oauth2/v2/auth"
TOKEN = "https://oauth2.googleapis.com/token"
READ_SCOPE = "https://www.googleapis.com/auth/calendar.readonly"
WRITE_SCOPE = "https://www.googleapis.com/auth/calendar.events"


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, request, fp, code, message, headers, newurl):
        return None


def consent(client_id, scopes):
    verifier = secrets.token_urlsafe(64)
    challenge = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest())
    state = secrets.token_urlsafe(32)
    outcome = {}

    class Callback(BaseHTTPRequestHandler):
        def setup(self):
            super().setup()
            self.connection.settimeout(3)

        def log_message(self, *_args):
            # The OAuth code travels in the local request URL.
            return

        def do_GET(self):
            url = urlsplit(self.path)
            values = parse_qs(url.query)
            received = values.get("state", [""])[0]
            if url.path != "/callback" or not hmac.compare_digest(received.encode(), state.encode()):
                self.send_error(400, "Invalid OAuth callback")
                return
            code = values.get("code", [""])[0]
            outcome.update(code=code)
            self.send_response(200 if code else 400)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(b"Google replied. Return to the terminal.")

    with HTTPServer(("127.0.0.1", 0), Callback) as server:
        server.timeout = 1
        redirect = f"http://127.0.0.1:{server.server_port}/callback"
        params = {
            "client_id": client_id,
            "redirect_uri": redirect,
            "response_type": "code",
            "scope": " ".join(scopes),
            "access_type": "offline",
            "prompt": "consent",
            "state": state,
            "code_challenge": challenge.rstrip(b"=").decode(),
            "code_challenge_method": "S256",
        }
        url = f"{AUTHORIZE}?{urlencode(params)}"
        print(f"Open the Google consent page if the browser does not open:\n{url}", flush=True)
        try:
            webbrowser.open(url)
        except webbrowser.Error:
            pass
        deadline = time.monotonic() + 240
        while not outcome and time.monotonic() < deadline:
            server.handle_request()
    if not outcome.get("code"):
        raise RuntimeError("Google consent did not complete")
    return outcome["code"], redirect, verifier


def connect(args):
    if not shutil.which(args.provision):
        raise RuntimeError("Install secrets-provision or pass its path with --provision")
    if not all(os.environ.get(key) for key in ("SECRETS_PLUGIN_DATA_DIR", "SECRETS_PLUGIN_MASTER_KEY")):
        raise RuntimeError("Configure SECRETS_PLUGIN_DATA_DIR and SECRETS_PLUGIN_MASTER_KEY for the vault")
    try:
        installed = json.loads(args.client_json.read_text())["installed"]
        client_id = installed["client_id"]
        client_secret = installed["client_secret"]
        if not all(isinstance(value, str) and value for value in (client_id, client_secret)):
            raise ValueError
    except (KeyError, TypeError, ValueError):
        raise RuntimeError("Use the JSON for a Google OAuth Desktop app client") from None
    scopes = [READ_SCOPE] + ([WRITE_SCOPE] if args.write else [])
    code, redirect, verifier = consent(client_id, scopes)
    body = urlencode({
        "client_id": client_id,
        "client_secret": client_secret,
        "code": code,
        "code_verifier": verifier,
        "redirect_uri": redirect,
        "grant_type": "authorization_code",
    }).encode()
    request = Request(TOKEN, data=body, headers={"Content-Type": "application/x-www-form-urlencoded"})
    try:
        with build_opener(NoRedirect()).open(request, timeout=15) as response:
            result = json.load(response)
    except HTTPError as error:
        raise RuntimeError(f"Google OAuth token exchange failed (HTTP {error.code})") from None
    refresh_token = result.get("refresh_token") if isinstance(result, dict) else None
    if not isinstance(refresh_token, str) or not refresh_token:
        raise RuntimeError("Google did not grant offline access (no refresh token)")
    granted = result.get("scope")
    if granted is not None and (
        not isinstance(granted, str) or not set(scopes).issubset(granted.split())
    ):
        raise RuntimeError("Grant all requested Calendar permissions and run the setup again")
    credentials = {
        "client_id": client_id,
        "client_secret": client_secret,
        "refresh_token": refresh_token,
    }
    subprocess.run(
        [args.provision, "calendar", "CALENDAR_PLUGIN_GOOGLE_CREDENTIALS"],
        input=json.dumps(credentials), text=True, check=True,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--client-json", type=Path, required=True, help="Google Desktop OAuth client JSON")
    parser.add_argument("--write", action="store_true", help="Also request permission to edit calendar events")
    parser.add_argument("--provision", default="secrets-provision", help="Path to secrets-provision")
    try:
        connect(parser.parse_args())
    except (OSError, ValueError, RuntimeError, subprocess.CalledProcessError) as error:
        print(f"calendar-google-connect: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
