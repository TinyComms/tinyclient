# Whole-Client Device Transfer & Onboarding (`tiny-transfer-1`)

Date: 2026-11-29. Repos: `tinyclient` and `tinyserver`.
Companion server spec: `tinyserver/docs/superpowers/specs/2026-11-29-device-transfer-design.md`.

## 1. Problem & Goals

Today, setting up Tiny on a second PC or phone requires signing in to every network and every Tiny server manually, then linking E2EE separately for each Tiny server via `tiny-link-1.` (`docs/e2ee-text-client.md`), and re-configuring appearance, notifications, privacy switches, per-user voice gains, custom sounds, and pins from scratch.

This design introduces a single, end-to-end encrypted **Transfer / Add a Device** flow across desktop and mobile that:

1. Works with **zero central Tiny cloud accounts or mandatory Tiny infrastructure**.
2. Supports both **Add a device** (default — both devices stay signed in) and **Move to this device** (old device quiesces and signs out after authenticated commit).
3. Transfers **portable settings, custom sounds, all Tiny servers (fresh independent sessions + fresh cross-signed E2EE devices + encrypted history + verified safety numbers)**, and handles every third-party network safely according to its real protocol constraints.
4. Supports **bidirectional QR pairing** (mobile scans PC in either direction; mobile scans mobile), **copy/paste transfer code** for PC↔PC, **optional same-LAN discovery** for 1-click PC↔PC, and an **offline Argon2id encrypted transfer file (`TNYT1`)** for off-LAN users with zero Tiny servers.
5. Preserves every existing security boundary in `docs/architecture.md` and `docs/e2ee-text-client.md` (no private signing key or MLS state ever leaves its device; `chatd` owns all secrets and sockets; GUI never touches keychain/SQLite).

---

## 2. Locked Product Decisions

| Decision | Choice |
|---|---|
| **Transfer modes** | Both: **Add a device** (default, both stay signed in) and **Move to this device** (old device quiesces and signs out *only after* authenticated `Committed` ACK). |
| **Third-party networks** | Protocol-safe per network (see §6): Telegram native MTProto login-token handoff (fallback to QR if 2FA/refused); Discord both modes; Slack & Teams in Move mode + opt-in with rotation caveat in Add mode; Google Messages in Move mode only; Signal never cloned (1-click "Link from Signal phone" card). |
| **Transport** | **Local-first**: Direct LAN TCP first (~1.5 s race) → fallback to **Tiny-server blind rendezvous relay** (`POST /v1/transfer/rendezvous` on one of the user's own Tiny servers) → **offline `TNYT1` encrypted file** (Argon2id passphrase) when off-LAN with 0 Tiny servers. Zero central Tiny cloud. |
| **Initiation UX** | Bidirectional QR (`role = offer \| request`), copy/paste text code for PC↔PC, and optional same-LAN discovery (mDNS/UDP) for 1-click PC↔PC paired via 6-digit PAKE (SPAKE2). |
| **Approval ceremony** | Always required on the approving (old) device: (1) enter the 6-digit confirmation code shown on the new device, (2) review peer name/OS + **Local Network vs. Remote Relay** badge + granular scope checkboxes, (3) native OS biometric/PIN via `protocol::device_approval::DeviceApproval` (same policy as `e2ee::linking`, including Linux explicit fallback). |
| **Target merge semantics** | **Smart additive merge**: works on fresh installs *and* already-configured installs. Existing accounts are kept untouched; duplicate Tiny servers are skipped (or offered E2EE history merge); incoming settings apply automatically on a fresh install and prompt before overwriting customized settings. |
| **Older Tiny servers** | Mode-aware fallback when `GET /v1/capabilities` lacks `device_handoff`: **Add** transfers server origin + name for a 1-click browser sign-in button (then finishes E2EE link); **Move** transfers the existing Bearer token and wipes it locally *without* calling `DELETE /v1/session`. |

---

## 3. Cryptographic Protocol (`crates/e2ee/src/transfer.rs`)

Pure Rust, zero I/O, reusing `p256`, `hkdf`, `sha2`, `aes-gcm`, `argon2`, `zeroize`, and `e2ee::archive` (AES-256-GCM STREAM in 64 KiB chunks).

### 3.1 QR & Text Transfer Code (`tiny-transfer-1.`)

```text
code = "tiny-transfer-1." || base64url(payload)
```

Binary payload (compact, versioned, ~90–160 bytes → QR Version 5–8):

| Field | Size / Type | Notes |
|---|---|---|
| `version` | `u8` (`1`) | Strict version check; unknown rejected |
| `flags` | `u8` | Bit 0: initiator role (`0 = New/Request`, `1 = Old/Offer`); Bit 1: `has_relay` |
| `session_id` | 16 bytes | CSPRNG random; binds transcript and AAD |
| `init_pub` | 33 bytes | Compressed SEC1 P-256 ephemeral public key |
| `secret` | 16 bytes | 128-bit CSPRNG out-of-band PSK (zeroized on drop, never logged) |
| `lan_count` | `u8` (0..=6) | Number of candidate LAN `ip:port` entries |
| `lan_addrs` | variable | Each: `1B family (4\|6)` + `4B\|16B addr` + `2B be port` |
| `relay_url` | optional UTF-8 | Length-prefixed (`u16`) `https://<origin>/v1/transfer/<token>` when `has_relay` is set |

- **TTL**: 5 minutes hard expiry; single-use.
- **QR/Screen hygiene**: On Android set `FLAG_SECURE` while showing transfer QR/codes; respect `STREAMER_HIDE_WINDOW` on desktop.

### 3.2 Handshake & Channel Key Derivation

#### Path A: QR / Copy-Paste Code (Out-of-Band 128-bit PSK)
Same construction as `crates/e2ee/src/link.rs`, extended with role binding:

1. Initiator holds `(sk_init, init_pub, secret, session_id)`.
2. Responder connects over LAN or relay and sends `HandshakeInit { resp_pub (33B), transcript_nonce (16B) }`.
3. Both derive:
   ```text
   z   = ECDH_P256(sk_mine, pub_theirs)
   okm = HKDF-SHA256(
           salt = secret,
           ikm  = z,
           info = "tiny-transfer-v1" || session_id || init_role || init_pub || resp_pub || transcript_nonce,
           L    = 67
         )
   k_new_to_old = okm[0..32]
   k_old_to_new = okm[32..64]
   check_digits = (u32::from_be_bytes([0, okm[64], okm[65], okm[66]]) % 1_000_000) formatted "%06u"
   ```
4. The **new device** displays `check_digits`; the **old device** requires the user to type `check_digits` (single-attempt strict abort on 3 wrong entries) before unlocking and sending secrets.

#### Path B: Same-LAN 1-Click Discovery (No QR / No Out-of-Band 128-bit PSK)
When a user on PC↔PC picks a discovered peer on LAN without scanning a QR or pasting a code, there is no out-of-band 128-bit secret in the mDNS/UDP beacon. To prevent active coffee-shop Wi-Fi MITM:

1. Discovery advertises only `{ session_id, role, device_label, os, tcp_port }` (no secrets, no user IDs, no server names, no account counts) on `_tinytransfer._tcp.local.` / link-local UDP broadcast while the transfer sheet is open.
2. The initiator generates a **6-digit single-use pairing PIN** shown on screen.
3. Both devices run **SPAKE2 over P-256** (or equivalent balanced PAKE) with password = `PIN` and `id_a || id_b || session_id` in the transcript, deriving `(k_new_to_old, k_old_to_new, confirm_tag)` plus a **1-shot abort**: any failed PAKE key-confirmation MAC permanently kills the session and rotates the PIN.
4. This gives cryptographic resistance against both offline brute-force and active LAN MITM with no extra UX step beyond entering the 6 digits.

### 3.3 Frame Encryption & Streaming Bulk Data

- **Control frames**: `u32_be frame_len || u64_be counter || AES-256-GCM(key, nonce = 0x00000000 || counter, aad = session_id || direction || counter, plaintext)`.
  - `direction = 0` (`New → Old`), `direction = 1` (`Old → New`).
  - Strict monotonic `counter >= next_in` check rejects replays, reordering, and reflection.
- **Bulk streams** (Tiny E2EE history archives, custom `.wav` sounds):
  - Encrypted with a fresh 256-bit `stream_key` using `e2ee::archive` (`AES-256-GCM` STREAM, 64 KiB chunks) and bound by `{ stream_id, stream_key, bytes, sha256 }` sent inside an authenticated control frame.
  - Over LAN, bulk chunks stream directly on the TCP connection (`frame_type = BulkChunk`).
  - Over a Tiny-server blind relay, bulk blobs upload via `PUT /v1/transfer/{token}/blob` (one bundled encrypted blob per mailbox, capped by `transfer_relay_max` / `e2ee_link_archive_max`).

### 3.4 Offline Transfer File (`TNYT1`)
For users with **0 Tiny servers** who cannot connect on the same LAN (e.g., transferring via USB / AirDrop / Syncthing):
- Same container security as `e2ee::backup` (`TNYB1`): magic `TNYT1` + Argon2id (`64 MiB`, `3` passes, `1` lane, 16B random salt) over a user passphrase (≥12 chars, validated on creation) + header as AEAD AAD + streamed `e2ee::archive` payload.
- Contains **portable settings, custom sounds, and opted-in transferable non-Tiny sessions** (Discord; plus Slack/Teams/Messages only if Move mode selected).
- **Never** contains Tiny E2EE private keys, MLS state, or Signal vaults. (If the user has Tiny servers, the UI recommends LAN or Tiny-server relay; `TNYT1` still carries Tiny server origins so the new device offers 1-click sign-in.)

---

## 4. End-to-End Message Flow

```text
New Device (chatd)                                Old Device (chatd)
──────────────────                                ──────────────────
1. [Transport established: LAN TCP or Tiny-server blind relay]
2. [Ephemeral P-256 ECDH + PSK (or LAN SPAKE2) → directional AES-256-GCM + 6-digit SAS]

   ─── HelloNew { os, device_label, platform_kind,     ───►
                  existing_accounts, capabilities }
                                                  Old device shows:
                                                  • Peer label, OS, LAN vs Remote badge
                                                  • 6-digit confirmation input
                                                  • Mode: [Add device | Move & sign out]
                                                  • Scope checkboxes (Settings, Tiny servers
                                                    + history scope, 3rd-party networks)
   ◄── OfferSummary { mode, tiny_servers[],            ───
                      networks[], settings_summary }
                                                  User enters 6 digits + completes
                                                  DeviceApproval (WinHello / TouchID / Biometric)

3. [Tiny Server Fresh Key Prep — Private keys stay on New Device!]
   For each selected Tiny server:
     New device generates fresh device_id + P-256 signing key locally
   For Telegram (if selected):
     New device calls MTProto auth.exportLoginToken → tg_login_token

   ─── ReadyForTransfer {                              ───►
         tiny_enrollments: [{ origin, device_id,
                              signature_pub, pkce_challenge }],
         telegram_tokens:  [{ account_id, login_token }],
         settings_policy:  Apply | Merge | Skip
       }
                                                  Old device executes:
                                                  • Tiny servers with `device_handoff`:
                                                    POST /v1/auth/device-handoff (with pkce_challenge)
                                                    → single-use 60s grant_code
                                                  • Tiny servers with E2EE:
                                                    cross-sign each (user_id, device_id, signature_pub)
                                                    pack e2ee::archive (cache + pins + verified.json)
                                                  • Telegram:
                                                    call MTProto auth.acceptLoginToken(login_token)
                                                  • Portable settings + custom sounds + opted-in tokens

   ◄── TransferPayload {                               ───
         mode,
         tiny_handoffs: [{ origin, grant_code | legacy_token_if_move,
                           cross_signature, approve_signer, archive_ref }],
         telegram_results: [{ account_id, accepted | needs_2fa | fallback }],
         other_sessions: [...],       // Discord; Slack/Teams/Messages per mode
         settings: [...],             // Portable (+ DesktopOnly if desktop→desktop)
         shell_prefs: {...},
         custom_sounds: [blob_ref],
         sqlite_stars_and_collapse: [...]
       }
   ◄── [Streamed Bulk Blobs: E2EE archives + custom .wavs] ───

4. [Atomic Staged Import on New Device]
   • Verify all SHA-256 hashes, cross-signatures, `settings::valid`, sound IDs
   • Redeem each Tiny `grant_code` + `pkce_verifier` at `POST /v1/auth/device-handoff/redeem`
     → fresh independent Bearer session!
   • Import E2EE archives & public trust pins into private `e2ee/` dir
   • Write keychain items atomically (using `session::pack` on Windows)
   • Register each Tiny E2EE device (`PUT /v1/e2ee/devices/{id}`) + upload 50 MLS key packages
   • Apply settings, custom sounds, stars, and portable `shell.prefs`
   • Start adapters

   ─── Committed { results_per_network }               ───►

5. [Old Device Post-Commit Finalization]
   • Always: zero all ephemeral keys, close LAN socket, DELETE server rendezvous mailbox
   • For Tiny E2EE: trigger immediate MLS commit of newly registered sibling devices
   • If mode == Move:
       - Sign out & forget transferred sessions locally
       - For older Tiny servers where raw token moved: wipe locally WITHOUT DELETE /v1/session
       - For Tiny servers with fresh handoff session: call DELETE /v1/session + revoke old E2EE device
       - Erase or keep local E2EE cache per user choice (default: erase on Move)
   • If connection dropped before Committed arrived in Move mode:
       NEVER wipe automatically; prompt user "Confirm transfer finished on your new device before signing out here."
```

---

## 5. Tiny Server Integration & Compatibility

Full server API, DB schema (`0061_device_transfer.sql`), limits, and privacy rules are specified in `tinyserver/docs/superpowers/specs/2026-11-29-device-transfer-design.md`. Client-side behavior:

1. **Capabilities check**: `GET /v1/capabilities` advertises `"device_handoff"` (plus boolean `device_handoff`, reflecting the owner's privacy switch) and `"transfer_relay"` (plus `transfer_relay_max`).
2. **Fresh session minting**: When `device_handoff == true`, the old device calls `POST /v1/auth/device-handoff` with a `pkce_challenge` (`SHA-256(verifier)` generated by the new device) and sends the resulting `grant_code` over the encrypted transfer channel. Even if a compromised relay somehow leaked `grant_code` (it can't — it's AES-256-GCM encrypted), `pkce_verifier` binds redemption exclusively to the new device.
3. **E2EE Call Identity Key (`e2ee/<account>/identity.key`)**:
   - **Never copied.** Each device keeps its own call identity key (follow-up task: migrate `identity.key` into the OS keychain alongside text device keys to close privacy finding C4).
   - **`verified.json`** (peer call safety-number verifications) **is** transferred inside the E2EE archive so the user doesn't lose verification marks.
4. **Community Owner Override / Older Servers**:
   - If `device_handoff` is disabled by the server owner or the server returns `404`:
     - **Add mode**: New device receives `{ origin, server_name, e2ee_pending_link }` and renders a 1-click **"Sign in to `<Server>`"** button in the post-transfer checklist. Once browser sign-in completes, the new device resumes E2EE approval smoothly.
     - **Move mode**: Only when the server lacks `device_handoff` entirely (404), the old device may hand over its existing Bearer token and immediately wipe it locally *without* revoking it server-side. If the server explicitly disabled `device_handoff` (`403 handoff_disabled`), the client **respects the owner's policy** and requires browser sign-in rather than sneaking a token across.

---

## 6. Third-Party Network Matrix

| Network | Add Companion Mode | Move Mode | Failure / Fallback UX |
|---|---|---|---|
| **Tiny** | Fresh session via `device_handoff` + fresh cross-signed E2EE device + history archive | Same + old device revokes its old session & old E2EE device after `Committed` | Older server or `handoff_disabled` → 1-click sign-in card (Move falls back to token move on older 404 servers only) |
| **Telegram** | New device runs `auth.exportLoginToken`; old device calls `auth.acceptLoginToken` → independent session | Same (then old device logs out its old session after `Committed`) | If Telegram requires 2FA password, prompt password on new device; if `acceptLoginToken` refused, 1-click QR sign-in card |
| **Discord** | Encrypted transfer of user token | Same + old device forgets token locally (do *not* call Discord logout, which invalidates the token!) | If Discord challenges token, normal sign-in sheet |
| **Slack** | Opt-in checkbox with explicit note (*"Slack may sign out one device when cookies rotate"*) | Transfer `xoxc` + `d` cookie + `user_agent`; old device stops adapter & forgets locally before new device connects | If expired/rotated, 1-click Slack sign-in card |
| **Teams** | Opt-in checkbox with caveat (*"Work/school accounts may ask to sign in again"*) | Transfer `refresh_token` + metadata; old device stops & forgets | If Entra/Conditional Access rejects refresh, 1-click Teams sign-in card |
| **Google Messages** | Excluded from token copy → post-transfer card *"Pair with your Android phone"* | Quiesce old Bugle long-poll → transfer pairing keys → old wipes after `Committed` | If phone rejects or conflicts, 1-click QR pair card |
| **Signal** | **Never copied** (Double Ratchet desync) → post-transfer card *"Link from your primary Signal phone"* | **Never copied** → same 1-click link card | Always clean linked-device pairing from primary phone |

---

## 7. Settings & Client State Portability

Add a compiler-enforced `Portability` enum next to `Kind` in `crates/protocol/src/settings.rs`:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Portability {
    /// Transfers across all platforms (PC↔PC, PC↔Mobile, Mobile↔Mobile).
    Portable,
    /// Transfers only between desktop platforms (Windows/macOS/Linux).
    DesktopOnly,
    /// Never transferred (hardware-bound, geometry, or local operational state).
    DeviceLocal,
}
```

Every setting key in `settings.rs` is matched exhaustively so future additions can never drift:

- **`Portable`**:
  - Appearance: `dark_theme`, `light_theme`, `accent`
  - Notifications & cues: `notify`, `notify_about`, `notify_direct`, `notify_groups`, `notify_mentions`, `notify_tiny`, `notify_reactions`, `notify_threads`, `notify_keywords`, `preview`, `preview_locked`, `calls`, `in_call`, `quiet_hours`, `quiet_from`, `quiet_to`, `calls_through`, `flash`, `badge`, `sounds`, `message_sound`, `mention_sound`, `ring_sound`, `sound`, `ringback`, `cue_joins`, `cue_mine`, `cue_connection`, `custom_sound` (+ `.wav` files in `<support>/sounds/`, SHA-256 verified against `sound:<id>`)
  - Privacy & behavior: `typing`, `receipts`, `presence_activity`, `require_call_e2ee`, `telegram_always_relay`, `signal_always_relay`, `link_previews`, `link_previews_unknown`, `keep_days`, `translate_to`, `translate_lang`, `streamer_mode`, `streamer_hide_window`, `streamer_detect_obs`, `telegram_download_*`
  - Voice/Video preferences (non-hardware): `join_muted`, `muted_talk`, `auto_watch_share`, `voice_volume`, `soundboard_volume`, `soundboard_favorites`, `echo_cancellation`, `noise_suppression`, `auto_gain`, `voice_quality`, `share_quality`, `share_resolution`, `share_fps`, `video_quality`, `camera_quality`, `camera_mirror`, `camera_blur`, and per-user `gain:<user_id>`
- **`DesktopOnly`**:
  - `ptt_key`, `priority_key`, `mute_key`, `deafen_key`, `push_to_talk`, `ptt_release_ms`, `keep_running`, `handle_network_schemes`
- **`DeviceLocal`**:
  - Hardware & calibration: `input`, `output`, `camera`, `sensitivity`, `input_volume`, `alert_volume`, `cue_volume`
  - Local ops & network: `cache_mb`, `log_level`, `log_ring`, `log_export`, `paused_until`, `proxy_mode`, `proxy_scheme`, `proxy_host`, `proxy_port`, `proxy_user` *(custom proxy may optionally be offered as an explicit opt-in checkbox on PC↔PC, never auto-applied onto mobile)*
- **`shell.prefs` (`crates/tinyclient/src/gui/app/prefs.rs`)**:
  - Transfers: `pins`, `autoplay`, `tiny_members`, `trusted_links`, `details_channels`, `details_directs`, `choices` (`text_step` desktop→desktop only).
  - Never transfers: `frame`, `call_popout_frame`, `conversation_windows`, `sidebar`, `right`, `open`, `lock`.
- **`chat.sqlite`**:
  - **Never copy raw SQLite or `media/` cache.** Export only lightweight user curation metadata: starred conversation keys (`starred = 1`) and locally collapsed group keys, re-applied cleanly once adapters populate rows.

---

## 8. Process Boundaries, Protocol RPCs & Mobile Hooks

Respects `docs/architecture.md` strictly (`tinyclient` GUI never reads keychain/SQLite or opens network sockets):

1. **`crates/e2ee`**:
   - New module `e2ee::transfer`: `TransferCode` (encode/parse), `TransferChannel` (ECDH+PSK & LAN SPAKE2 handshake, AEAD framing), `BundleManifest`, `Tnyt1File` (Argon2id offline export/import).
2. **`crates/protocol`**:
   - `settings::Portability` + `settings::portability(key)`.
   - New IPC requests (`Request::Transfer*`) & hub change events (`Change::Transfer(TransferState)`):
     - `TransferOffer { shell_prefs }` (old device starts listener + optional Tiny relay rendezvous → returns QR string, LAN discovery status, session handle)
     - `TransferRequest` (new device starts listener → returns QR string + LAN discovery handle)
     - `TransferJoin { code_or_lan_peer, pin }` (scanner connects to peer)
     - `TransferApprove { digits, mode, selection }` (old device verifies SAS, runs `DeviceApproval`, streams payload)
     - `TransferApply { settings_policy, shell_prefs_out }` (new device commits staged import, returns portable `shell_prefs` to GUI)
     - `TransferCancel` / `TransferExportFile { path, passphrase, selection }` / `TransferImportFile { path, passphrase }`
   - New mobile platform hook `protocol::qr_scan::QrScanner` (registered in `crates/tinyclient/src/mobile.rs` alongside `WebSignIn` and `DeviceApproval`):
     - **iOS**: `AVCaptureSession` + `AVCaptureMetadataOutput` (`AVMetadataObjectTypeQRCode`) in a native modal sheet via `objc2`.
     - **Android**: CameraX preview activity + barcode decoder (`ZXing` / pure-Rust `rqrr` on YUV luma plane so zero Play Services dependency!).
3. **`crates/chatd`**:
   - New module `chatd::transfer`: LAN TCP transport, mDNS/UDP discovery, Tiny-server relay client, Telegram `AcceptLoginToken` bridge, Tiny `device-handoff` & batched E2EE cross-signing, and **atomic staging directory** (`<support>/transfer-staging/<id>/`, 0700) that validates every hash, signature, and setting before touching keychain or SQLite.
   - Reuses `session::save` (including Windows Credential Manager deflate packing) and `DeviceApproval`.
4. **`crates/tinyclient` (GUI)**:
   - **Fresh install / Welcome screen**: Prominent **"Transfer from another device"** button next to "Sign in" (shows QR immediately + "Scan QR" on mobile + "Paste code / Import file / Nearby PCs" on desktop).
   - **Signed-in Settings**: Settings › **Devices & Transfer** ("Add or move to another device…" + "Export transfer file…"). Existing Server Settings › Encryption › "Link a device" remains for single-server E2EE linking.
   - **Post-Transfer Checklist**: Clean summary showing what succeeded immediately (Tiny servers, Telegram, Discord, settings) and 1-click buttons for any network needing interactive sign-in (Signal, Google Messages, older/strict Tiny servers, 2FA Telegram, org-blocked Teams).

---

## 9. Threat Model Summary

| Threat | Mitigation |
|---|---|
| **QRLJacking / remote social-engineering** (attacker sends screenshot of their QR) | Mandatory 6-digit SAS typed on approving device + explicit **Remote Relay vs. Local Network** warning + OS biometric `DeviceApproval` + granular consent checkboxes. |
| **Passive/active coffee-shop Wi-Fi attacker** | QR path uses ephemeral P-256 ECDH + 128-bit out-of-band PSK + SAS; LAN discovery path uses SPAKE2 PAKE with 1-shot abort on mismatch. |
| **Hostile / curious Tiny server relaying transfer** | Server sees only opaque AEAD ciphertext + random rendezvous token; `grant_code` redemption is PKCE-bound to new device; new device verifies cross-signatures and trust pins locally; mailbox wiped on completion/5-min TTL. |
| **Compromised / lost target device later** | Independent Tiny session tokens + independent hardware-local E2EE device keys → revoking one device never breaks the other and immediately cuts off future MLS epochs. |
| **Partial failure / crash during Move mode** | New device stages & validates everything atomically before committing; old device **never** signs out or wipes until it receives an authenticated `Committed` ACK. |
| **Malicious / malformed transfer payload** | Every setting validated by `settings::valid`; custom sounds validated by WAV header + SHA-256 matching 16-hex `<id>`; archives strictly bounded and schema-checked before writing; no arbitrary file paths accepted. |

---

## 10. Phased Implementation Plan

### Phase 1 — Core Transfer Engine, Tiny Server Handoff, LAN & Settings
- **`tinyserver`**: Migration `0061_device_transfer.sql`, `POST /v1/auth/device-handoff` + `/redeem`, owner privacy toggle, `GET /v1/capabilities` flags, `audit_log` + live notification.
- **`tinyclient`**:
  - `protocol::settings::Portability` classification + transfer IPC contract.
  - `crates/e2ee/src/transfer.rs` (QR format, ECDH+PSK channel, framing, `TNYT1` offline file).
  - `crates/chatd/src/transfer/` (LAN TCP transport, atomic staged import, Tiny server handoff + batched E2EE cross-signing + history archive streaming, Discord/Slack/Teams/Messages mode-safe handlers).
  - Desktop & mobile transfer UI (QR display, paste code, 6-digit SAS + `DeviceApproval`, checkboxes, post-transfer checklist).
  - Unit tests + headless `e2e/scenarios/` proving fresh Tiny session minting, E2EE cross-signing, settings portability, and Move-mode safety.

### Phase 2 — Blind Relay Fallback, Mobile Native QR Scanner & LAN Discovery
- **`tinyserver`**: `POST /v1/transfer/rendezvous` + unauthenticated high-entropy `/v1/transfer/{token}` message & blob relay (TTL 5 min, rate-limited, wiped on `DELETE`).
- **`tinyclient`**:
  - Happy-Eyeballs LAN → Tiny-server blind relay transport.
  - Native mobile QR scanner hook (`AVCaptureMetadataOutput` on iOS; CameraX + pure-Rust `rqrr` on Android).
  - Same-LAN PC↔PC discovery + SPAKE2 PAKE pairing.

### Phase 3 — Native Telegram Handoff & Polish
- **`tinyclient`**:
  - `adapters/telegram`: `auth.exportLoginToken` ↔ `auth.acceptLoginToken` automated handoff over the transfer channel (with 2FA password prompt and QR fallback).
  - Follow-up: migrate Tiny call `identity.key` into OS keychain (closing privacy finding C4).
