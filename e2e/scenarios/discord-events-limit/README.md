# Discord: a server on screen and its events

`fixture.py` is a Discord on loopback with two servers. It answers the first server's event list
once and rate limits every request for it after that, the way Discord does.

`drive.py` opens a channel of the other server, then the first server and one of its channels. It
waits while messages arrive in the other server, then opens a second channel. The app has to show
that channel's messages, and to have asked for the events once.

Before the fix the app asked for the events again each time its list of servers was read, which a
message in an opened channel of a server not on screen causes. Each ask waited out Discord's limit
on the account's one command thread, so the second channel stayed empty.

It needs `pyautogui` and `tesseract`. All data is invented.
