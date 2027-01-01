# Stream pop-outs

A call can float each person's screen share and webcam in its own pop-out window, remote and mine.
Each pop-out has its own full-screen toggle, Escape closes full screen before the window, and each
stream kind remembers its own size and place.

The driver starts this build's `--shot` window on a made-up Tiny call carrying a screen share and
two cameras, then presses the call's own pop-out, resize, full-screen and Escape paths through
`TINYCLIENT_SHOT_STEPS`. It checks the running app's log for the real pop-out windows, exact
stream placeholder, full-screen flags and per-kind saved frames. The base build has one shared
pop-out window and no pop-out or main-window full screen, so independent pop-outs, per-kind frames
and full screen all fail there.
