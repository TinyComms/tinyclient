# message-fetch-state

The real shipped window against a loopback Mattermost server invented for this scenario.

1. Channel A's old messages are cached by a first window, then chatd is restarted on the same
   `TINYCLIENT_DIR` so no in-memory freshness window can answer the open.
2. With the server holding A's posts answer, the window opens on A: the old messages are on
   screen and the thin "checking" line is up.
3. The server answers A with one new message: the line goes and the conversation is current.
4. Opening channel B while the server answers its posts with 500 puts the check failure note up.

The server then recovers, but the scenario does not click Retry: clicking a button needs native
window input, and there is no existing helper in this repository that does that on all three
desktop platforms. Unit tests cover the parts: a retry starts a new check, and chatd asks the
network again once its backoff has passed. The click itself is not covered.

The driver only builds, drives and observes the shipped desktop programs. It writes its fake
Mattermost data for invented people and posts, starts `chatd` and `tinyclient` from
`E2E_APP_DIR`, strips inherited shell variables from the child environment, uses a fresh
`TINYCLIENT_DIR` under `E2E_OUT`, stops only the processes it started, and writes
`steps.jsonl` beside its output. Its observations are the pane's three `info` log lines, which
reflect what is drawn after the 400 ms delay.
