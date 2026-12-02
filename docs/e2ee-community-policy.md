# Community Encryption Root Key & Policy

This document specifies the client-side policy format, root-key storage, and member pinning rules
for `GET /v1/e2ee/community` and `PUT /v1/e2ee/community` (TinyComms/tinyclient#294).

## 1. Policy format (`policy` JSON bytes)

The `policy` field sent to `PUT /v1/e2ee/community` is UTF-8 JSON (base64-encoded on the wire):

```json
{
  "v": 1,
  "require_invite_signing": false,
  "require_e2ee_new": false,
  "n": 3
}
```

- `v`: integer schema version (`1`).
- `require_invite_signing`: reserved. Invites carry no capability key yet, so nothing enforces it
  and the settings page offers no switch for it.
- `require_e2ee_new`: when `true`, every channel, direct message and group a member's client
  makes is end-to-end encrypted, whatever the server says it allows. A client that cannot make it
  encrypted refuses to make it.
- `n`: counts up with every policy signed under one root. The signature covers it. A member's
  client keeps the highest `n` it accepted and treats a policy with a lower one as not valid, so
  an older signed policy cannot be served again. Policies from before this field count as `0`.
- Clients ignore unknown fields when reading a policy so newer fields remain forward-compatible.

## 2. Root key and signature

- `root_key`: 65-byte uncompressed NIST P-256 public key (`0x04 || X || Y`), base64-encoded.
- `policy_signature`: ASN.1 DER ECDSA P-256 signature over
  `SHA-256("tiny-e2ee-v1 community-policy" || policy_bytes)`, base64-encoded.
- Updating the policy under the same `root_key` increments `version`.
- Publishing a different `root_key` requires `replace: true`; otherwise the server returns
  `409 root_exists`. Invalid keys or signatures return `400 bad_e2ee`.

## 3. Where the owner's root private key lives

- The root private key is generated on the owner's device (NIST P-256 scalar, PKCS#8 DER).
- It is stored locally as `community_root.pkcs8` in the account's owner-only (`0700` / owner-only
  ACL) E2EE directory. It is never uploaded or logged. It is not yet sealed under the account's
  keychain key, unlike the device's other secrets.
- If the owner loses all devices holding the private key, another `manage_server` holder can
  publish a new root with `replace: true`; every member's app will warn about the replacement.

## 4. Member pinning and root-change warnings

The record is read when the app starts, when the server announces a change (`e2ee.community`),
and when the Encryption page opens. While a replaced root waits to be acknowledged, the client
sends nothing to that server. Acknowledging pins the root that was shown, and only with a policy
that root signed.

Every member's client pins the community root key on first sight in
`<support>/e2ee/Tiny-<account>/text/community_pin.json`:

1. **No root set (`root_key == null`, `version == 0`):** show "No root key set".
2. **First sight (`root_key` present, valid signature, no local pin):** pin `root_key` and
   `version`, and show `Root key set · version N`.
3. **Same root, same or newer version, valid signature:** update pinned `version` silently.
4. **Different root (`pinned.root_key != server.root_key`):** flag `root_changed = true` and
   surface a prominent warning to the member showing both the previous and new root key
   fingerprints until the member explicitly acknowledges and re-pins the new root.
5. **Invalid signature:** mark `signature_valid = false` and warn the member that the server's
   policy signature did not verify.
