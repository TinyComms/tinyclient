# 11 · Catch up

What waits for you, from every network, in one pile you work through. It is the pane the Inbox
shows while no conversation is open. Code: `crates/tinyclient/src/gui/catch_up.rs`, with the
pile as pure data in `catch_up/stack.rs` and what it looks like in `catch_up/draw.rs`. Every size
and colour is a token of `01-system.md`.

```
| Catch up  6 conversations, 17 messages                       Mark all read | strip 52
|                                                                             |
|        ┌ focused: header, its unread messages, actions ──────────┐          | one raised card
|        └─────────────────────────────────────────────────────────┘          |
|          row 48: avatar · mark · name · place · line · time · badge         | on canvas
|          row 48                                                             |
```

## 1. Where

- The Inbox with nothing open, on a desktop window. People has its own pane
  (`05-people-presence.md`); a phone shows its list instead of a pane.
- `⌘J`, the list icon in the Inbox title strip, View › Catch up and the palette's `Catch up` open
  it from anywhere: they go to the Inbox and close the open conversation. `⌘[` from a conversation
  opened here comes back to it.
- **A window with room for one pane** shows the Inbox's list, and Catch up in its place once it is
  asked for. The sidebar button brings the list over it; `esc`, with nothing left to close, gives
  the list its place back.

## 2. The pile

- **What is in it:** every conversation with something unread. Muted, hidden and archived ones and
  message requests never; a thread only when followed or when it mentions you.
- **Order:** first where someone waits on you (a mention, or a direct or group message from a
  person), newest first; then the rest, newest first.
- **It never moves under you.** What arrives joins below the focused conversation, in order among
  the ones not reached yet, or updates its own row in place. The focused one stays focused. One
  that is read somewhere else leaves the pile, unless it is the focused one.
- **Source:** the Inbox rows, at once, then `AllUnreads` with the messages. chatd lists 30 at a
  time; the strip says `more to come`, and the rest is asked for when the pile is empty. The
  request reads live history on Slack, so it runs when the pane comes up and again on a change, at
  most every 20 s. In between, single rows are read from chatd's store.

## 3. Drawing

- **Column:** at most 720, centred in the pane, 16 from its edges.
- **Row 48:** the Inbox's own parts. The place is `text_faint` after the name; the line is
  `text_soft`. The mark is drawn where the Inbox draws it.
- **Focused:** the one `raised` card, radius 12, padding 12. Its header's second line is the place
  (`Moss & Lichen › Trail`, `Direct message`). Then the newest five unread messages in the
  conversation's own type, with `Show 9 earlier` above them, which opens the conversation. A name
  and time where the sender changes; none in a direct message. A picture is a thumbnail, 160 high
  at most, and keeps its place while it loads. A spoiler or view-once file says
  `Hidden until you open it`. A press on a picture, a mention or an unknown link opens the
  conversation. Custom emoji are drawn, their name until the picture is here.
- **Actions:** ghost buttons with their keycap, under the messages. One the conversation cannot do
  is absent: no Reply in a read-only channel, no Mute where the network has no timed mute.
- **Reply:** the conversation's composer, a card of its own under the raised one; the actions leave
  while it is open. It is the main composer: the same drafts, formats, files, limits and
  encryption. Where nothing can be sent it shows the composer's reason (`You blocked this person.`
  with Unblock).
- **With message previews off** (Settings), rows show the place and the card says
  `Message previews are off. Open it to read.`

## 4. Keys and actions

| Key | Does |
| --- | --- |
| `J` / `K`, `↓` / `↑` | Next, previous |
| `E` | Done: marks it read, the next one opens |
| `R` | Reply here. `↵` sends, marks the one it answered read and moves on; `esc` leaves, and what was typed stays as the draft |
| `H` | Later: 20 minutes, 1 hour, 3 hours, tomorrow at 9:00 (`1`–`4`). A reminder on the last unread message, and it leaves the pile until then, still unread. Disabled until a message has loaded |
| `M` | Mutes for 8 hours and moves on |
| `↵` | Opens the conversation |
| `Z` | Brings back the last one put away, where it was: unread from where reading had stopped, reminder removed, notifications as they were before the mute |

Letters act only while the pane has the focus: never in a text field, under the palette or a menu.
Holding a key moves but never puts away a second conversation. A toast at the bottom right says
what was done, with `Undo Z`, for 8 s; `Z` works after it has gone. After a reply the toast offers
no Undo, because the message is sent, and `Z` takes back the action before it. `Mark all read` is
one action, and one Undo.

Leaving a reply that chatd has not taken yet does not lose it or send it twice: its text goes
with the draft, clears when it is sent, and stays with the reason when it is not.

## 5. Other states

- **Loading:** only when the Inbox itself has nothing to show yet: the card and five rows in their
  own geometry, after 150 ms.
- **Finished:** `You're caught up` 16/600, `Nothing new is waiting for you.`, and up to five drafts
  you left (`Draft to Priya Raman: …`), each opening its conversation. No illustration.
- **An account that is offline or signed out:** one line above the pile, and in place of the
  finished line: `Harbor Labs is offline, so anything new there isn't listed.`
- **chatd cannot answer:** `Can't load what's new`, its words, and `Try again`.
