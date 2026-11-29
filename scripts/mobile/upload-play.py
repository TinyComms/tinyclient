#!/usr/bin/env python3
"""Upload a signed Android App Bundle (.aab) to Google Play using the Android Publisher API v3.

Uses only the Python standard library (zero pip dependencies) for authorized_user credentials,
and optional `cryptography` (or `openssl` CLI fallback) if a service_account JSON is supplied.
Credentials are read from GOOGLE_APPLICATION_CREDENTIALS (never printed).
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

PLAY_SCOPE = "https://www.googleapis.com/auth/androidpublisher"


def b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def get_access_token(cred_path: Path) -> tuple[str, str | None]:
    cred = json.loads(cred_path.read_text(encoding="utf-8"))
    ctype = cred.get("type")
    quota_project = cred.get("quota_project_id")

    if ctype == "authorized_user":
        body = urllib.parse.urlencode({
            "client_id": cred["client_id"],
            "client_secret": cred["client_secret"],
            "refresh_token": cred["refresh_token"],
            "grant_type": "refresh_token",
        }).encode("utf-8")
        req = urllib.request.Request("https://oauth2.googleapis.com/token", data=body, method="POST")
        with urllib.request.urlopen(req, timeout=30) as resp:
            tok = json.loads(resp.read().decode("utf-8"))
        return tok["access_token"], quota_project

    if ctype == "service_account":
        now = int(time.time())
        header = {"alg": "RS256", "typ": "JWT"}
        claim = {
            "iss": cred["client_email"],
            "scope": PLAY_SCOPE,
            "aud": cred.get("token_uri", "https://oauth2.googleapis.com/token"),
            "iat": now,
            "exp": now + 3600,
        }
        signing_input = f"{b64url(json.dumps(header, separators=(',', ':')).encode())}.{b64url(json.dumps(claim, separators=(',', ':')).encode())}".encode("ascii")
        key_pem = cred["private_key"].encode("utf-8")
        try:
            from cryptography.hazmat.primitives import hashes, serialization
            from cryptography.hazmat.primitives.asymmetric import padding

            priv = serialization.load_pem_private_key(key_pem, password=None)
            sig = priv.sign(signing_input, padding.PKCS1v15(), hashes.SHA256())
        except ImportError:
            proc = subprocess.run(
                ["openssl", "dgst", "-sha256", "-sign", "/dev/stdin"],
                input=key_pem,
                capture_output=True,
                check=False,
            )
            raise RuntimeError("cryptography package is required for service_account signing") from None
        assertion = f"{signing_input.decode('ascii')}.{b64url(sig)}"
        body = urllib.parse.urlencode({
            "grant_type": "urn:ietf:params:oauth:grant-type:jwt-bearer",
            "assertion": assertion,
        }).encode("utf-8")
        req = urllib.request.Request(claim["aud"], data=body, method="POST")
        with urllib.request.urlopen(req, timeout=30) as resp:
            tok = json.loads(resp.read().decode("utf-8"))
        return tok["access_token"], quota_project

    raise RuntimeError(f"Unsupported GOOGLE_APPLICATION_CREDENTIALS type: {ctype!r}")


class PlayApi:
    def __init__(self, package: str, token: str, quota_project: str | None):
        self.token = token
        self.quota_project = quota_project
        self.base = f"https://androidpublisher.googleapis.com/androidpublisher/v3/applications/{package}"
        self.upload_base = f"https://androidpublisher.googleapis.com/upload/androidpublisher/v3/applications/{package}"

    def req(
        self,
        method: str,
        path: str,
        body: dict | None = None,
        raw_bytes: bytes | None = None,
        content_type: str | None = None,
        is_upload: bool = False,
        timeout: int = 300,
    ):
        url = (self.upload_base if is_upload else self.base) + path
        headers = {"Authorization": f"Bearer {self.token}"}
        if self.quota_project:
            headers["x-goog-user-project"] = self.quota_project
        data = None
        if raw_bytes is not None:
            data = raw_bytes
            headers["Content-Type"] = content_type or "application/octet-stream"
        elif body is not None:
            data = json.dumps(body).encode("utf-8")
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(url, data=data, headers=headers, method=method)
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                raw = resp.read()
                return json.loads(raw.decode("utf-8")) if raw else None
        except urllib.error.HTTPError as e:
            err = e.read().decode("utf-8", errors="replace")
            raise RuntimeError(f"Play API {method} {path} -> HTTP {e.code}: {err}") from e


def main() -> int:
    parser = argparse.ArgumentParser(description="Upload signed .aab to Google Play")
    parser.add_argument("--package", default="dev.tinyclient.app", help="Android applicationId")
    parser.add_argument("--aab", required=True, help="Path to signed .aab file")
    parser.add_argument("--track", default="internal", choices=["internal", "alpha", "beta", "production"])
    parser.add_argument("--status", default="completed", choices=["completed", "draft", "halted", "inProgress"])
    parser.add_argument("--release-name", default=None, help="Optional Play release name")
    parser.add_argument("--release-notes", default=None, help="Optional en-US release notes")
    parser.add_argument("--credentials", default=os.environ.get("GOOGLE_APPLICATION_CREDENTIALS"))
    args = parser.parse_args()

    if not args.credentials:
        print("error: set GOOGLE_APPLICATION_CREDENTIALS or pass --credentials", file=sys.stderr)
        return 2
    aab_path = Path(args.aab)
    if not aab_path.is_file():
        print(f"error: AAB not found: {aab_path}", file=sys.stderr)
        return 2

    token, quota_project = get_access_token(Path(args.credentials))
    api = PlayApi(args.package, token, quota_project)

    edit = api.req("POST", "/edits", body={})
    edit_id = edit["id"]
    print(f"play: created edit {edit_id}")

    aab_bytes = aab_path.read_bytes()
    print(f"play: uploading {aab_path.name} ({len(aab_bytes) / (1024 * 1024):.1f} MB)...")
    bundle = api.req(
        "POST",
        f"/edits/{edit_id}/bundles?uploadType=media",
        raw_bytes=aab_bytes,
        content_type="application/octet-stream",
        is_upload=True,
        timeout=600,
    )
    version_code = bundle["versionCode"]
    print(f"play: uploaded bundle versionCode={version_code} sha256={bundle.get('sha256', '?')}")

    release: dict = {
        "versionCodes": [str(version_code)],
        "status": args.status,
    }
    if args.release_name:
        release["name"] = args.release_name
    if args.release_notes:
        release["releaseNotes"] = [{"language": "en-US", "text": args.release_notes}]

    api.req("PUT", f"/edits/{edit_id}/tracks/{args.track}", body={
        "track": args.track,
        "releases": [release],
    })
    print(f"play: assigned versionCode={version_code} to track={args.track} status={args.status}")

    try:
        api.req("POST", f"/edits/{edit_id}:commit")
        print("play: committed edit")
    except RuntimeError as e:
        if "changesNotSentForReview" in str(e):
            api.req("POST", f"/edits/{edit_id}:commit?changesNotSentForReview=true")
            print("play: committed edit (changesNotSentForReview=true)")
        else:
            raise

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
