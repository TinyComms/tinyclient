# 10 · Tiny server

A self-hosted Tiny server is laid out as Discord lays out a server, with voice controls as
TeamSpeak has them. More than one Tiny server can be signed in. Each has text channels and
direct messages as well as voice rooms. Code: `crates/tinyclient/src/gui/tiny/`. Wire contract
and permissions:
`docs/architecture.md` (Tiny requests) and the server-management contract. Every size and colour
is a token of `01-system.md`.

```
| rail 72 | server column (sidebar) | home or channel, flex          | members 248 |
|         | ▾ header 52             | top bar 52, hairline under it                |
|         | text channels, then     | home: icon, name, welcome,     | search      |
|         | categories and seats    |   who is in voice, who online  | role groups |
|         | call dock (in a call)   | channel: stage of tiles,       | Offline     |
|         | user panel 52           |   call bar                     |             |
```

The server opens on its **home**, never on a form. A control the account may not use is
absent, not disabled (`tiny/model.rs` decides, and is where it is tested). On a server older
than capabilities (`GET /v1/capabilities` is 404), every check falls back to the saved role and
only what that server knows is offered: no categories, no roles, no bans, timeouts, server mute
or move; Kick removes, Roles is Owner / Admin / Member.

## 1. Server column

- **Header (the sidebar's title strip):** the server's icon 24 (squared, radius 6), its name
  16/600 and a 14 chevron; the whole is a 36 high button that lights `hover`, `selected` while
  its menu is open (the chevron becomes a close glyph). The menu, below it, 240 wide: Invite
  people · Server settings · — · Create channel · Create category · — · Copy server address ·
  — · Servers (a check per signed-in server, when there are several) · Join another server ·
  Sign out of this server… (`danger`, asks first) · Delete my account on this server… (`danger`,
  asks for the server's name first). Only what is allowed shows; Server settings
  always shows, its pages read-only where they must be.
- **Before the server answers,** the column is its own list as shapes: a section label, four text
  channel rows, then two categories with their rooms and a seat under the first, all at the
  heights and insets those rows will take, in static `hover` and `raised` blocks. They are not
  controls until they are rows, so nothing lights under the pointer.
- **Text channels** come first, under a header "TEXT CHANNELS" (omitted when there are none).
  A row is 28: hash glyph, name, unread badge. A click opens that conversation in the ordinary
  pane without leaving the server.
- **Direct messages** sit under the text channels and above the voice categories, under a header
  "DIRECT MESSAGES" with a `+` button that opens a member picker (the header is omitted when
  there are none). One row per direct (or group) conversation on this server, newest first by
  last activity, capped at 20 with a "Show all" row that opens People: avatar 20 with presence
  dot, name, unread badge. Clicking a row, or choosing Message in a person menu, opens the
  conversation in the ordinary pane without leaving the server. The same conversations stay in
  People and the Inbox.
- **Categories** fold, under the text channels. The name as it was typed, 11/600 `text_faint`; its
  chevron comes on hover, and stays while folded, with the room count. A `+` on hover creates a
  channel in it. A server without categories has one header, "Voice channels", for its rooms.
- **Voice channel row,** 30: volume glyph 16 (`positive` when I am in it), name 13, a 12 radio glyph
  when push to talk is required, and occupancy as plain words, `3 of 12` (or `3`), `warning` when
  full. Click shows the channel, double-click joins, right-click: Join (or Leave call) · Edit
  channel (Server Settings › Channels, at this channel; on an older server, Rename…) · Copy
  channel link · Delete channel… (asks first).
- **Seats** under their channel, 28: a 24 face under the room's name, a green ring around it while
  they speak, the name in the role's colour, a faint `you` on mine, then seat glyphs, each with a
  tooltip, in this order: priority speaker (megaphone, `accent_text`), server deafened / deafened
  (headphones off, `danger` / `text_faint`), server muted (mic off, `danger`), can't speak here
  (mic off, `warning`), muted (mic off, `text_faint`), then "Sharing their screen" (`monitor-up`,
  accent) and "Camera on" (`video`, accent) when the seat says so. Right-click is the person menu.
- **Drag:** a seat onto another channel moves them (`TinyCallMove`, only where the person menu
  would offer Move to that channel); a channel onto a channel puts it above, onto a category
  header to that category's end; a category onto a category puts it above. Drop targets light
  `accent_soft`. The new order is drawn at once and sent whole (`TinyLayout`).
- **User panel,** 52 at the column's foot on `rail`, under the call dock when a call is up:
  avatar 32 with presence, my name 13/600, then a line: while the call is up, four 10 signal
  bars and `Voice connected · 38 ms` (coloured by the link's grade, 07 §7a: `positive`,
  `warning` at Fair, `danger` at Poor); `Connecting…` and `Reconnecting…` in `warning` while it
  is; else `Seated in Lounge`, `Online` or `Connecting…` (the socket). A failed call is the
  dock's to tell, never "Voice connected". Three 32 buttons, each focusable with a ring: mic,
  headphones (each struck and on `danger_soft` when off; without a call they choose what the
  next call starts with), and a cog that opens Settings › Voice. A click on the line opens
  **Call health**, 288 wide, above it: the bars, "Call health" and the grade in words at the
  right in its colour, up to three hints (glyph by level: alert in `danger` or `warning`, info,
  check in `positive`) over a hairline, then channel, channel bitrate, ping, jitter, loss, sent
  and received kb/s, path (Direct UDP, Direct TCP, Relayed) and codec, read about once a second
  from `CallStats` while the call is up; until media flows, it says what mediad said instead.
- **Call dock** over the panel, while a call of this server is up: the compact bar of 07 §2
  (bars, `Voice connected`, `Lounge / Night Shift`, the security slot, Leave).

## 2. The pane

- **Top bar** 52 with a hairline under it, across the pane and the member list: back and
  forward, then a
  crumb to the server name, a chevron, the volume glyph and the channel name, then a hairline
  and its topic (`text_soft`, truncating), and chips: `3 of 12` (or `3 in call`, `warning`
  when full), `Push to talk` (`accent_soft`), `96 kb/s`. At the right, the member list toggle
  (28, lit while shown), clear of the window's buttons.
- **Before the server answers,** the pane is the splash of `01-system.md` §3: the server's mark
  56, `Tiny server` 20/600, and one line, "Getting this server's channels, people and rooms.",
  with the mark breathing while it waits. In a window too narrow for the sidebar the column's
  shapes sit above it, as the list sits above the home or the channel once it loads.
- **Home** has no top bar: the server's name 28/600 stands over the page, with Invite raised, settings
  and People beside it (and Join <default channel> while that one is empty); the description under
  it, and the welcome for who joined lately, never the owner. Then the live rooms and group calls,
  as many beside each other as fit: faces 56 with a green ring around who talks, Join (or `Full`,
  `You're here`), the name with `1 of 4` where there is a limit, and who is heard, "Halvard is
  talking". Tabs `All · Channels · People · Moderation · Admin`, those my role can see. **All** has
  **For you** (mentions, unread direct messages and what a moderator has to act on), then the
  timeline by day: a conversation has a 40 face, its name, and who said what; a log row has the
  actor's face with the subject's over it, 28 each. A timeout or ban still running says until
  when. A conversation under For you is not in the timeline. The other tabs are the timeline alone.
- **Channel:** the room stage carries the call's video (`07-calls.md` §6): one received H.264 picture (a watched share, or the active speaker's camera) plus local self-view. Direct calls on a Tiny server draw their picture in the conversation's call view (and a compact preview above the dock while away). The stage holds a tile per person, 196 × 148, radius 12, `raised`, centred and
  wrapping: avatar 64, name 13/600 in the role colour, `You` chip, then the most serious state
  as a chip (`Server muted` and `Can't speak here` in `danger`, `Priority speaker` in
  `accent_soft`, else `text_soft`), and `Muted for you` or the volume I set for them. A
  speaker's tile has a 2 `positive` edge and a 12 px glow of it at 25 % (`accent_text` while a
  priority speaker talks). My own tile follows my call at once (mute, deafen, and my ring lit
  exactly while I am heard), not the server's echo, and carries my signal bars, top left, which
  open Call health; anyone else's ring lights on mediad's speaking edge or the server's,
  whichever comes first. The seat glyphs repeat in the tile's corner, with `volume-x` in
  `warning` when I muted them for me. **Hover** a tile: at its foot, round 28 buttons on
  `overlay`, Volume (anyone but me: the person menu, slider first) and Focus. **Click** a
  tile (or Enter on it; tiles are in the tab order with a focus ring) to focus it: that person
  is drawn 420 × 300 with avatar 112 and the name 16/600, the rest below in a wrapping row;
  click again, or its ✕, to go back. Changing channel unfocuses. Right-click a tile for the
  person menu.
- **Banner,** over the stage, 640 at most, radius 10, while my call here is not simply up:
  `Connecting to Lounge…` (`accent_wash`, Cancel);
  `Connection lost. Reconnecting…` (`warning_soft`, "Your seat is kept while the call finds its way back.", Leave);
  or the failure as the dock words it (`danger_soft`, Rejoin where one may come back, and ✕).
  The titles do not count elapsed seconds. Resume is three tries in two minutes, after 1 s, 2 s, and 3 s (`07` §7a).
  Removed from the call, a lost connection and "In a call on another device" offer Rejoin (or
  Join here); a ban, a timeout, a deleted channel and removal from the server do not, and
  nothing on a Tiny server offers to "open in" another app.
- **Call bar,** floating 20 above the bottom: a pill on `overlay` holding round 44 buttons
  (each in the tab order with a focus ring) for mute, deafen, share and camera when the room allows video, devices (Settings › Audio &
  video) and Call health (the signal bars), then Leave (`danger_fill`, phone-off glyph; Cancel
  while connecting). The mute button rings `positive` while I am heard. A moderator's mute or
  deafen, or a channel where I can't speak, holds its button on `danger_soft` at 55 % and says
  so in its tooltip and in a pill over the bar ("A moderator muted you here", "You can't speak
  in this channel"). **Pills** over the bar, 30 high: "You're muted · ⌘⇧M to talk"
  (`danger_fill`, 07 §2a); push to talk, when V8 or the room asks for it, `Push to talk ·
  hold F` on `overlay` (with no key: "pick a key in Settings › Voice", in `warning`, opening
  it), lit `Talking` on `positive` while the key is held and `Priority speaking` on `accent`
  for the priority key; and Call health's most serious hint, when it is `Bad`, in `warning`,
  opening Call health. Under it, only while echo cancellation is switched off in Settings ›
  Voice, "Echo cancellation is off: wear headphones…". Not in the call: Join channel
  (primary, 36) and which microphone and speaker it will use; a full channel says "Lounge is
  full · 12 of 12" and "Someone has to leave before you can join." An empty channel is an
  empty state with the same Join.
- **Moved by a moderator:** the call goes on in the new room, a toast says "Moved to Raid night
  by a moderator" wherever I am, and the dock says it for 4 s. (`call.moved` does not say who;
  when it does, the name goes in place of "a moderator".)
- **Member list,** 248, on `canvas`, hairline at its left: a search field, then groups with
  a header `Moderator` and its count `2` beside it (a dot in the role colour): owners, then the roles shown
  separately by rank, then everyone else online, then Offline at 45 % opacity. Rows 44: avatar
  32 with presence, name 13/500 in the role colour, a crown for owners, `You`; a second line
  says where they sit, or `Timed out` in `warning`. It hides when the pane would go under 440.
  Without a live socket nobody's presence is known, and nobody is listed offline.
- **Hover card,** beside the row (280): avatar 56, name in role colour, `This is you`, email
  for those who manage people, role chips (dot and name), Joined and Seen (`Online now` or
  `Last seen 2 h ago`), the channel they are in, and a timeout's end.

## 3. Person menu

Opens on right-click wherever a person is drawn: a seat, a tile, the member list, the home.
260 wide. Head: avatar 28, name in role colour, their top role (or `You`). The name opens
Profile, the same modal as a click on the row. There is no Profile row. Then:

- Change picture, for me. Message, for anyone else, and Call when the server advertises `direct_calls`, the person is not a bot, and I am not already in a call with them.
- **For you** (anyone but me): volume, a slider 0 to 200 % with a tick at 100 that it snaps to
  within 4 %, its value at the right; Mute for me, or Unmute for me once they are muted, with
  the volume icon. Sent as `CallGain` when let go: chatd keeps it per account (`gain:<user id>`)
  and applies it to every call on that account, this one at once; the menu reads chatd's kept
  values back. The item stays open and the words flip at the click.
- **Moderation** (each where the account outranks them and holds the bit in that room):
  Server mute / Server unmute (mic) and Server deafen / Server undeafen (headphones). Each stays
  open, and the words and icon flip at the click, before the server confirms. Move to ▸ (rooms
  with their occupancy), Disconnect from call, Remove timeout when they are timed out, Timeout ▸
  (60 s, 5 min, 10 min, 1 h, 1 day, 1 week; Remove timeout first when timed out).
- Roles ▸ (a check per role this account may assign, with its colour dot; the check flips at the
  click; on an older server Owner, Admin, Member), Kick… and Ban… (`danger`, each a modal).
- Copy name, when they have one. Copy user ID.

Submenus open beside their item on hover. A toggle keeps the menu open; everything else closes it.

## 4. Modals

`components::modal`, over the scrim, 440 (480 for invites): title, words, fields, Cancel and the
action last. Kick: a reason for the audit (on a newer server). Ban: reason and `1 day · 7 days ·
30 days · For good`. Delete channel and Delete category say what happens to what is inside.
Create channel (in a category when opened from one), Rename channel, Create category: one name
field, 1 to 80 characters. **Invite people:** role chips (assignable roles only), a label, Max
uses `1 · 5 · 10 · 25 · No limit`, Expires after `30 min · 1 hour · 1 day · 7 days · Never`
(Never for owners and manage_server); an older server offers Member or Admin. The result, shown
once: the four steps, the `tc1.` code in a field with Copy, where it opens and its terms
("It works 5 times, for 1 day, and will not be shown again."), Done.

## 5. Server Settings

A full-window overlay over the rail and every pane (`canvas`), Escape or the round close
button (top right, `ESC` under it) leaves. Left column 232 on `sidebar`: the server's icon and
name, then pages under group labels: **Server** Overview, Roles · **People** Members, Invites,
Bans · **Voice** Channels, Voice & media · **Security** Audit log, Privacy, Sign-in, Danger zone (in
`danger`). A page shows only where `settings::Page::visible` allows. Content at most 740 wide,
title 20/600 and one sentence. A page that edits keeps a draft; while it differs, an
unsaved-changes bar floats at the foot (`overlay`, radius 10, `shadow_modal`): "You have
unsaved changes." (or the server's refusal in `danger`), Reset, Save changes.

**Overview:** icon 96 with Upload image (the system's file panel; sent at once, as Discord
does) and Remove; server name with a count of 80; description (500) and welcome message (2000)
as multi-line fields; default channel and AFK channel as pickers; the AFK timeout as `Off · 1
min · 5 min · 15 min · 30 min · 1 hour`. Read-only cards for those who may not change it.

Every page is one function in `settings/<page>.rs`; what they share (field, card, table head and
52 rows, role chip, 28 colour swatch, check box, switch row, the allow / inherit / deny cell, a
picker's face) is `settings/kit.rs`. A list opened from a picker is a `menu` below it. A
confirmation is a tiny modal over the overlay; the dangerous ones ask for the server's name to
be typed (`Type “Night Shift” to go on.`) before their action lights. A refusal shows in the
unsaved-changes bar for a save, in the modal for a modal, else as a toast. Each page opens at
its top.

- **Roles** (manage_roles, a server with roles): a 232 column — Create role (primary, makes
  "New role" just below my rank and picks it), then the roles most senior first, each a 36 row
  with a grip (only below my rank), its colour dot, name, a lock when it is at or above me, and
  its member count; @everyone last, under a hairline. Drag a role onto another to take its
  place (`TinyRoleOrder`, drawn at once). The editor: colour dot, name and count; for a locked
  role a `warning` note; name (not for @everyone); colour as eleven swatches (none and ten) and
  a hex field; "Show separately in the member list"; then the permissions in five cards —
  General, Membership, Voice, Moderation, Advanced — each row a name, one line of what it lets
  people do, and a switch. A bit I don't hold myself is faint and can't be switched on. Delete
  role (`danger`, asks, says how many lose it). Name, colour, hoist and permissions wait for
  Save.
- **Members:** search (name or email), a role filter and `n of m`; a table — check box, avatar
  32 with presence, name in role colour (crown, `You`, `Timed out`, `Sign-in group` chips),
  email under it for those who manage people, up to two role chips and `+n`, joined, last seen
  (`Online` in `positive`), and `…` for the person menu (right-click works too). Only people I
  outrank can be ticked; the head box ticks every one listed. With some ticked, a bar on
  `accent_wash`: `n selected`, Add role ▾ and Remove role ▾ (each role with how many it would
  change), Kick (one reason for all), Clear.
- **Invites:** a note that a code is shown once; Create invite (the same modal as the header
  menu), `n invites open`, Revoke all (asks). Table: label (or "No label") and when it was last
  used, made by ("Server setup" for the owner invite printed at setup), roles, `uses / max`
  (`∞` without a limit), expires (relative), Revoke — anyone's with manage_invites, my own with
  create_invites.
- **Bans:** search; table — avatar, name and email, the reason (wrapping), banned when and by
  whom, until (`For good` or relative), Unban (asks).
- **Channels:** Create channel (in the picked one's category) and Create category; a tree —
  `No category` (a drop target), then each category (grip, name, room count) and its
  rooms (volume glyph, name, push-to-talk and lock glyphs when they have overrides). Drag as in
  the column (`TinyLayout`). A channel's editor: name, topic, user limit as `−  8  +` with No
  limit, bitrate as a 280 slider 16–128 in steps of 8 with a tick at 64 and words for it
  (`Clear speech`, `Voice, the default`, `Music`), Video and Push to talk required switches, then
  **Permissions:** a chip per role (a dot on those with an override here) and, for the chosen
  role, each channel permission with what someone holding only that role ends up with here
  (`Can` in `positive`, `Can't`) and a three-cell control: deny (cross, `danger_soft`),
  inherit (minus), allow (check, `positive_soft`). Editable where the account has manage_roles
  and manage_channels and the role is below its rank. Delete channel / category (asks). On a
  server older than categories, a channel has only its name. Opened from a channel's "Edit
  channel", that channel is picked.
- **Voice & media,** read-only: server health (audio up / down / off from `/health`, the address,
  tinyserver's version, who is in voice), reaching the server (UDP, else TCP, port 50000; my
  own call's path when I'm in one), each channel's limit, bitrate and talk mode, and my own
  connection's numbers while I'm in a call here.
- **Audit log:** Anyone ▾ and Everything ▾ (Members, Roles, Invites, Channels, Categories,
  Voice moderation, Server) filters; a card of rows — a 32 round glyph by kind (ban, kick,
  timeout, crown, move, mic-off, shield, user-plus, volume, server), the sentence with names
  ("Mara Okafor changed Leila Haddad's roles."; "Server setup" when the server did it), the
  reason when given, then `13 h ago · Oct 28, 2026 at 4:04 AM`. The setup's run of `bootstrap`
  rows reads as one ("The server was set up, and 3 owner invites were printed."). Load older
  entries reads the next 50 (`TinyAudit`, `before` the last row) until a short page says that's
  everything. An older server shows the rows it sent with the page, unfiltered.
- **Privacy** (a server with `first_run_setup`): what the server keeps about its members — what a
  new account keeps from a sign-in provider, who sees when members were last online, and how they
  sign in. Everyone reads it: a member as three short cards in fixed words
  (`tiny_setup::keeps`, from the three values `GET /v1/server` gives everyone), an owner in the
  server's own words under "Right now", with "Change it" below, which is the form of the first-run
  screen and saves from the unsaved-changes bar. An owner who never answered also gets "Keep what
  I have".
- **Sign-in:** the provider (its name from `/v1/auth/config`, kept by chatd as
  `TinyCommunity::provider`), the server, how many joined by sign-in group, and a note that
  group mapping is set on the server; me — avatar, name, "Signed in through {provider}" (or "Signed in through the server's provider" when the name is missing), email,
  member since, user ID with Copy; Sign out everywhere (`danger`, asks; `TinySignOutEverywhere`).
- **Danger zone** (owners): Transfer ownership — pick a member (not an owner), "Then stop being
  an owner myself", Transfer ownership… (typed confirmation; makes them an owner first, then
  unmakes me); Revoke every invite (typed confirmation).

### First-run setup

The first time an owner opens a server that lists `first_run_setup` and whose `GET /v1/setup`
says `needed`, a full-window page (`canvas`, 760 wide, the same overlay as Server Settings and
drawn above everything else) asks "Set up {server}". Escape or Later puts it away, and it comes
back the next time the server is opened; nothing is applied until the owner says so, and the
server is the only place the answer is kept. It shows, in this order:

1. The two presets as radio cards (the server's `title` and `summary`; Privacy faint, with the
   server's `unavailable` words, where the server has no passkeys).
2. Customize, which opens each choice with the server's `question` and every option's `title` and
   `effect`. A choice with nothing to act on here (`relevant: false`) is dimmed and says so. An
   option that needs passkeys the server lacks is faint; one that needs a passkey of the owner's
   own says so while it is picked.
3. The server's `always` lines.
4. What a choice touches (how many members have no passkey, how many addresses are stored) and
   "Also remove the email addresses already on file", off, with a plain warning that it cannot be
   undone.
5. A refusal, in words, with a way on: `owner_needs_passkey` offers "Add a passkey for me"
   (`TinyPasskeyLink`: chatd asks `POST /v1/me/passkeys/link` and opens the link in the system
   browser; a sign-in older than ten minutes is told to sign in again first);
   `members_without_passkey` says how many cannot sign in until given a passkey link and offers
   "Do it anyway" (`allow_lockout`); `passkeys_unavailable` says the server has none.

Under the sign-in choice sits a checklist of what switching to passkeys needs: the provider is
named, the owner's own passkey is ticked or not, and members without one are counted from the
total. Switching to passwords is the same, by who has a password (or either). Each line with
something to do has its button. "Send links…" asks chatd for a link per member; they come back in a
modal with a copy button each, to be handed out by hand. The Privacy page has "Make a sign-in
link…" at any time, for one member who is locked out. The
Sign-in page in Settings has a Passkeys section for the signed-in member: list, add, rename and
remove their own passkeys (`settings/passkeys.rs`), and make new recovery codes. Where the server
takes passwords it also has their username and "Change password", or "Set a password". Removing the
last passkey is refused, in words, while no recovery code or password is left.

Where the sign-in choice takes passwords and the server says its `password_rules`, "Password rules"
sits under the choices: the shortest password (8 to 64 characters, by Shorter and Longer) and a
check box each for upper and lower case letters, a number and a symbol. They go in the same Save, and
only when changed. The Privacy page says what is in force as "A new password needs", and so does the
Sign-in page, to every member.

The foot holds Later, Keep what I have (an empty answer, `{}`, and a complete one) and Apply
(or "Use Privacy" with a preset picked). What it shows and sends is `tiny_setup.rs`, tested
without a window. It is shown to no one but an owner of a server with the feature: not an admin
with every permission, not a bot, and not on an older server.

`TINYCLIENT_SHOT_CALL=tiny_<state>` (`gui/call/shot.rs`) draws a made-up call in the room I
sit in, `--tiny-menu stats` opens Call health and `--tiny-focus n` focuses the nth tile.
`--tiny-settings <page>` opens a page for a screenshot, with `--tiny-pick n` (the nth role,
channel, or n members ticked), `--tiny-override <role>`, `--tiny-scroll <px>`, `--tiny-owner`
and `--tiny-confirm transfer|codes`. `--tiny-setup first|custom|refused|checklist|links|privacy|change|change-anyway|member`
draws first-run setup (with Privacy picked and the choices open, after a refusal, with the sign-in
checklist, or with passkey links handed out) or the Privacy page (`change-anyway` with Privacy
picked, so Save reads "Switch anyway"), over a made-up outline. `--tiny-settings signin` draws
the Sign-in page with its Passkeys section. The demo's Night Shift has data for every page.

## 6. On a phone

The rail stays beside the list, and the server is one column under its header: icon, name and
chevron (the menu), then compose and People, one of each. Under it, three words: **Channels**,
**Messages**, **Home**, 44 high; Messages has the unread direct messages as a plain number after it.
Everything on the page starts at 16 and ends at 16. The lists run behind the system's bar at the
foot, with its height as padding inside them. The tab is kept while a conversation is open. Back
clears the find field first, then goes from Messages or Home to Channels. Labels are in sentence
case with no count after them.

- **Find,** on Channels and Messages: one raised field, 44, "Find in Premier". It filters in place, as you type, over text channels, voice rooms, direct messages
  and members. Results stay in groups of those names; the group holding the best match leads, and
  the best match leads its group. A member who already has a direct message is found under
  Messages only. An address matches by the part before the `@` until one is typed. Clear is the
  field's cross; nothing found reads "Nothing here called “zebra”".
- **Channels:** rooms with people in them are first and only there, each with **Join** (absent when
  the room is full; the room I am in reads "You're here" instead) and its people under the name:
  28 faces, rows of 40, names in the role's colour. An empty room is a quiet row and is joined from
  its page. A text channel with something new is `text` 600 with a dot, and its last line under it,
  who said it in their colour. `+` on a category is there for who may create.
- **Messages:** the Inbox's own row, with presence, preview, time, badge, and the live pill (people
  in the call) after the name; newest first, muted as the Inbox shows it. Resting on a row opens
  the Inbox's sheet. **People** follows: members with no direct message yet, online first. A tap
  starts one, resting opens the person sheet of §3. With no direct messages one plain line stands
  above them.
- **New message,** from compose or People's `+`: a page with the search focused and members online
  first. A tap on a name opens the direct message. The box at the right of a row, 44, picks it for
  a group instead; from then on a tap on any row picks, and the foot has the one primary button,
  "Message" for one person and "Start group with 3 people" for more. The boxes are absent where
  the server has no groups.
- **People** is a page: back, search and `+` are 44, the direct messages are the rows of Messages.
  A tap on a member opens the profile, with Call beside Message where the server has direct
  calls. Resting on one opens the person sheet. Opening a conversation from anywhere closes the page.

`--tiny-tab channels|messages|home` picks the tab (and draws a call that is up as its bar),
`--tiny-find <words>` fills the find field, `--tiny-people` opens People, `--tiny-message <user id>`
then chooses Message on a member, `--tiny-menu message` rests on a direct message,
`--tiny-modal new-message` opens the picker with `--tiny-pick n` people picked, and `--tiny-empty`
is the server before anyone or anything is in it.
