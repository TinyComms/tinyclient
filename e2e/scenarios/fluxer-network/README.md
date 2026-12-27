# Fluxer network

The desktop driver starts a fresh profile signed in to the loopback Fluxer instance in
`fixture.py`: an address nobody hard-coded, one server with one text channel, and a message in it.
The driver finds the channel with the switcher, opens it, reads the message, types an answer and sends it. The
instance records what it was sent, and a second later somebody writes back over the gateway. The
driver checks the words the instance received exactly, and reads the live answer on the screen.

The base build has no Fluxer, so the channel is never found and the second step fails there.

The drivers use PyAutoGUI and Tesseract. The people and messages are invented. The scenario signs
in to no real instance and joins no call: sign-in, calls and refusals are covered by
`crates/chatd/tests/fluxer.rs`, and the call engine by `crates/mediad/tests/livekit.rs`.
