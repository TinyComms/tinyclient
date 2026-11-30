#!/usr/bin/env python3
"""Fetch active App Store provisioning profiles via the App Store Connect API.

Uses only the Python 3 standard library plus the `openssl` CLI (and `plutil` on
macOS when `--xcodeproj` is specified) — zero third-party pip packages.

Never prints private keys, JWTs, or secret material.
"""

from __future__ import annotations

import argparse
import base64
import datetime as dt
import json
import os
import plistlib
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

ASC_PROFILES_URL = (
    "https://api.appstoreconnect.apple.com/v1/profiles"
    "?filter[profileType]=IOS_APP_STORE"
    "&filter[profileState]=ACTIVE"
    "&include=bundleId"
    "&limit=200"
)

REQUIRED_BUNDLE_IDS: tuple[str, ...] = (
    "dev.tinyclient.app",
    "dev.tinyclient.app.share",
    "dev.tinyclient.app.broadcast",
)

DEFAULT_TEAM_ID = "B75G95PDVV"


def b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def find_openssl() -> str:
    found = shutil.which("openssl")
    if found:
        return found
    if os.name == "nt":
        for candidate in (
            r"C:\Program Files\Git\usr\bin\openssl.exe",
            r"C:\Program Files\Git\mingw64\bin\openssl.exe",
        ):
            if os.path.isfile(candidate):
                return candidate
    raise FileNotFoundError("openssl CLI not found on PATH")


def _read_asn1_len(buf: bytes, offset: int) -> tuple[int, int]:
    if offset >= len(buf):
        raise ValueError("Truncated ASN.1 length")
    first = buf[offset]
    offset += 1
    if first < 0x80:
        return first, offset
    num_bytes = first & 0x7F
    if num_bytes == 0 or offset + num_bytes > len(buf):
        raise ValueError("Invalid ASN.1 length encoding")
    length = int.from_bytes(buf[offset : offset + num_bytes], "big")
    return length, offset + num_bytes


def der_to_raw_ecdsa_p256(der: bytes) -> bytes:
    """Convert an ASN.1 DER SEQUENCE { INTEGER r, INTEGER s } signature to 64-byte raw r||s."""
    if not der or der[0] != 0x30:
        raise ValueError("Expected ASN.1 SEQUENCE (0x30) for ECDSA signature")
    seq_len, pos = _read_asn1_len(der, 1)
    seq_end = pos + seq_len
    if seq_end != len(der):
        raise ValueError(f"ASN.1 SEQUENCE length mismatch: expected {seq_end}, got {len(der)}")

    if pos >= seq_end or der[pos] != 0x02:
        raise ValueError("Expected ASN.1 INTEGER (0x02) for ECDSA r")
    r_len, pos = _read_asn1_len(der, pos + 1)
    if pos + r_len > seq_end:
        raise ValueError("Truncated ASN.1 INTEGER for ECDSA r")
    r_bytes = der[pos : pos + r_len]
    pos += r_len

    if pos >= seq_end or der[pos] != 0x02:
        raise ValueError("Expected ASN.1 INTEGER (0x02) for ECDSA s")
    s_len, pos = _read_asn1_len(der, pos + 1)
    if pos + s_len > seq_end:
        raise ValueError("Truncated ASN.1 INTEGER for ECDSA s")
    s_bytes = der[pos : pos + s_len]
    pos += s_len

    if pos != seq_end:
        raise ValueError("Unexpected trailing bytes in ASN.1 ECDSA signature")

    r_trimmed = r_bytes.lstrip(b"\x00")
    s_trimmed = s_bytes.lstrip(b"\x00")
    if len(r_trimmed) > 32 or len(s_trimmed) > 32:
        raise ValueError(
            f"ECDSA signature component exceeds 32 bytes (r={len(r_trimmed)}, s={len(s_trimmed)})"
        )
    return r_trimmed.rjust(32, b"\x00") + s_trimmed.rjust(32, b"\x00")


def build_asc_jwt(key_path: Path, key_id: str, issuer_id: str) -> str:
    if not key_path.is_file():
        raise FileNotFoundError(f"ASC private key file not found: {key_path}")
    now = int(time.time())
    header = {"alg": "ES256", "kid": key_id, "typ": "JWT"}
    payload = {
        "iss": issuer_id,
        "iat": now - 30,
        "exp": now + 600,
        "aud": "appstoreconnect-v1",
    }
    header_b64 = b64url(json.dumps(header, separators=(",", ":")).encode("utf-8"))
    payload_b64 = b64url(json.dumps(payload, separators=(",", ":")).encode("utf-8"))
    signing_input = f"{header_b64}.{payload_b64}".encode("ascii")

    openssl_bin = find_openssl()
    proc = subprocess.run(
        [openssl_bin, "dgst", "-sha256", "-sign", str(key_path)],
        input=signing_input,
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        err = proc.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"openssl ES256 signing failed (exit {proc.returncode}): {err}")

    raw_sig = der_to_raw_ecdsa_p256(proc.stdout)
    return f"{header_b64}.{payload_b64}.{b64url(raw_sig)}"


def parse_iso_datetime(value: str) -> dt.datetime:
    if not value:
        return dt.datetime.min.replace(tzinfo=dt.timezone.utc)
    normalized = value[:-1] + "+00:00" if value.endswith("Z") else value
    parsed = dt.datetime.fromisoformat(normalized)
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=dt.timezone.utc)
    return parsed


def fetch_active_app_store_profiles(jwt_token: str) -> dict[str, dict[str, Any]]:
    data_items: list[dict[str, Any]] = []
    bundle_id_by_rel_id: dict[str, str] = {}

    next_url: str | None = ASC_PROFILES_URL
    while next_url:
        req = urllib.request.Request(
            next_url,
            headers={
                "Authorization": f"Bearer {jwt_token}",
                "Accept": "application/json",
            },
            method="GET",
        )
        try:
            with urllib.request.urlopen(req, timeout=30) as resp:
                body = json.loads(resp.read().decode("utf-8"))
        except urllib.error.HTTPError as exc:
            err_body = exc.read().decode("utf-8", errors="replace").strip()
            raise RuntimeError(
                f"App Store Connect API request failed with HTTP {exc.code}: {err_body}"
            ) from None
        except urllib.error.URLError as exc:
            raise RuntimeError(f"App Store Connect API connection failed: {exc.reason}") from None

        data_items.extend(body.get("data") or [])
        for inc in body.get("included") or []:
            if inc.get("type") == "bundleIds":
                identifier = (inc.get("attributes") or {}).get("identifier")
                rel_id = inc.get("id")
                if rel_id and identifier:
                    bundle_id_by_rel_id[rel_id] = identifier

        next_url = (body.get("links") or {}).get("next")

    selected: dict[str, dict[str, Any]] = {}
    for prof in data_items:
        attrs = prof.get("attributes") or {}
        if attrs.get("profileType") != "IOS_APP_STORE":
            continue
        if attrs.get("profileState") != "ACTIVE":
            continue

        rel_data = ((prof.get("relationships") or {}).get("bundleId") or {}).get("data") or {}
        bundle_identifier = bundle_id_by_rel_id.get(rel_data.get("id", ""))
        if bundle_identifier not in REQUIRED_BUNDLE_IDS:
            continue

        exp_str = str(attrs.get("expirationDate") or "")
        exp_dt = parse_iso_datetime(exp_str)
        candidate = {
            "id": str(prof.get("id") or ""),
            "bundle_id": bundle_identifier,
            "name": str(attrs.get("name") or ""),
            "uuid": str(attrs.get("uuid") or ""),
            "expirationDate": exp_str,
            "_exp_dt": exp_dt,
            "profileContent": str(attrs.get("profileContent") or ""),
        }
        prev = selected.get(bundle_identifier)
        if prev is None or candidate["_exp_dt"] > prev["_exp_dt"]:
            selected[bundle_identifier] = candidate

    missing = [bid for bid in REQUIRED_BUNDLE_IDS if bid not in selected]
    if missing:
        found_str = ", ".join(sorted(selected.keys())) or "(none)"
        missing_str = ", ".join(missing)
        raise RuntimeError(
            f"Missing active IOS_APP_STORE provisioning profile(s) for bundle ID(s): "
            f"{missing_str}. Found: {found_str}"
        )

    for bid in REQUIRED_BUNDLE_IDS:
        prof = selected[bid]
        if not prof["name"] or not prof["uuid"] or not prof["profileContent"]:
            raise RuntimeError(
                f"Incomplete provisioning profile metadata for {bid}: "
                f"name={prof['name']!r}, uuid={prof['uuid']!r}, has_content={bool(prof['profileContent'])}"
            )

    return selected


def install_profiles(selected: dict[str, dict[str, Any]]) -> None:
    home = Path.home()
    target_dirs = (
        home / "Library" / "MobileDevice" / "Provisioning Profiles",
        home / "Library" / "Developer" / "Xcode" / "UserData" / "Provisioning Profiles",
    )
    for dest_dir in target_dirs:
        dest_dir.mkdir(parents=True, exist_ok=True)

    for bid in REQUIRED_BUNDLE_IDS:
        prof = selected[bid]
        uuid = prof["uuid"]
        if "/" in uuid or "\\" in uuid or ".." in uuid:
            raise ValueError(f"Refusing unsafe profile UUID: {uuid!r}")
        raw_bytes = base64.b64decode(prof["profileContent"])
        for dest_dir in target_dirs:
            dest_file = dest_dir / f"{uuid}.mobileprovision"
            dest_file.write_bytes(raw_bytes)
            print(f"Installed {bid} -> {dest_file}")


def patch_xcodeproj(pbxproj_path: Path, selected: dict[str, dict[str, Any]], team_id: str) -> None:
    if not pbxproj_path.is_file():
        raise FileNotFoundError(f"Xcode project.pbxproj not found: {pbxproj_path}")

    conv = subprocess.run(
        ["plutil", "-convert", "json", "-o", "-", str(pbxproj_path)],
        capture_output=True,
        check=False,
    )
    if conv.returncode != 0:
        err = conv.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"plutil -convert json failed (exit {conv.returncode}): {err}")

    doc = json.loads(conv.stdout.decode("utf-8"))
    objects = doc.get("objects")
    if not isinstance(objects, dict):
        raise RuntimeError(f"Unexpected pbxproj JSON structure in {pbxproj_path}: missing 'objects'")

    patched = 0
    patched_bundle_ids: set[str] = set()
    for obj in objects.values():
        if not isinstance(obj, dict):
            continue
        if obj.get("isa") != "XCBuildConfiguration" or obj.get("name") != "Release":
            continue
        settings = obj.get("buildSettings")
        if not isinstance(settings, dict):
            continue
        bundle_id = settings.get("PRODUCT_BUNDLE_IDENTIFIER")
        if bundle_id not in selected:
            continue

        profile = selected[bundle_id]
        settings["CODE_SIGN_STYLE"] = "Manual"
        settings["CODE_SIGN_IDENTITY"] = "Apple Distribution"
        settings["CODE_SIGN_IDENTITY[sdk=iphoneos*]"] = "Apple Distribution"
        settings["DEVELOPMENT_TEAM"] = team_id
        settings["PROVISIONING_PROFILE_SPECIFIER"] = profile["name"]
        patched += 1
        patched_bundle_ids.add(bundle_id)

    expected = len(REQUIRED_BUNDLE_IDS)
    if patched != expected or patched_bundle_ids != set(REQUIRED_BUNDLE_IDS):
        missing = sorted(set(REQUIRED_BUNDLE_IDS) - patched_bundle_ids)
        raise RuntimeError(
            f"Expected to patch {expected} Release XCBuildConfiguration entries "
            f"(one per required bundle ID), but patched={patched}, "
            f"patched_bundle_ids={sorted(patched_bundle_ids)}, missing={missing}"
        )

    tmp_path: Path | None = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="w", suffix=".json", encoding="utf-8", delete=False
        ) as tmp:
            json.dump(doc, tmp)
            tmp_path = Path(tmp.name)

        write_back = subprocess.run(
            ["plutil", "-convert", "xml1", "-o", str(pbxproj_path), str(tmp_path)],
            capture_output=True,
            check=False,
        )
        if write_back.returncode != 0:
            err = write_back.stderr.decode("utf-8", errors="replace").strip()
            raise RuntimeError(
                f"plutil -convert xml1 failed (exit {write_back.returncode}): {err}"
            )
    finally:
        if tmp_path is not None and tmp_path.exists():
            tmp_path.unlink()

    print(f"Patched {patched} Release build configurations in {pbxproj_path}")


def write_export_options(
    out_path: Path, selected: dict[str, dict[str, Any]], team_id: str
) -> None:
    out_path.parent.mkdir(parents=True, exist_ok=True)
    export_options: dict[str, Any] = {
        "method": "app-store-connect",
        "teamID": team_id,
        "signingStyle": "manual",
        "signingCertificate": "Apple Distribution",
        "uploadSymbols": True,
        "manageAppVersionAndBuildNumber": False,
        "provisioningProfiles": {
            bid: selected[bid]["name"] for bid in REQUIRED_BUNDLE_IDS
        },
    }
    with out_path.open("wb") as fh:
        plistlib.dump(export_options, fh, fmt=plistlib.FMT_XML, sort_keys=True)
    print(f"Wrote ExportOptions plist -> {out_path}")


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Fetch and apply active IOS_APP_STORE provisioning profiles via ASC API."
    )
    parser.add_argument("--key-path", required=True, type=Path, help="Path to ASC .p8 private key")
    parser.add_argument("--key-id", required=True, help="App Store Connect API Key ID")
    parser.add_argument("--issuer-id", required=True, help="App Store Connect API Issuer ID")
    parser.add_argument(
        "--team-id",
        default=DEFAULT_TEAM_ID,
        help=f"Apple Developer Team ID (default: {DEFAULT_TEAM_ID})",
    )
    parser.add_argument(
        "--xcodeproj",
        type=Path,
        default=None,
        help="Path to Tiny.xcodeproj/project.pbxproj to patch Release configs via plutil",
    )
    parser.add_argument(
        "--export-options-out",
        type=Path,
        default=None,
        help="Path to write ExportOptions.plist",
    )
    parser.add_argument(
        "--install-profiles",
        action="store_true",
        help="Install <UUID>.mobileprovision into Xcode provisioning profile directories",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Authenticate, fetch & validate the 3 active profiles, print summary, and exit without writing files",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    jwt_token = build_asc_jwt(args.key_path, args.key_id.strip(), args.issuer_id.strip())
    selected = fetch_active_app_store_profiles(jwt_token)

    print(f"Resolved {len(selected)} active IOS_APP_STORE provisioning profiles:")
    for bid in REQUIRED_BUNDLE_IDS:
        prof = selected[bid]
        print(
            f"  - {bid}: {prof['name']} "
            f"(UUID={prof['uuid']}, expires={prof['expirationDate']})"
        )

    if args.dry_run:
        print("Dry run complete; no files written.")
        return 0

    if args.install_profiles:
        install_profiles(selected)
    if args.xcodeproj is not None:
        patch_xcodeproj(args.xcodeproj, selected, args.team_id)
    if args.export_options_out is not None:
        write_export_options(args.export_options_out, selected, args.team_id)

    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        raise SystemExit(1)
