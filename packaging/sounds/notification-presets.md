# Felt, Grove and Mist

These optional notification sounds use three original instrumental takes from Google Lyria 3 Clip. The prompts requested isolated felt piano and harp plucks, bamboo tongue drum strikes, and a felt-damped music box. No chat material or user recordings went into the prompts.

| File | Arrangement | Duration |
| --- | --- | --- |
| `felt.ogg` | A muted D5 attack with a quiet D4 underneath | 500 ms |
| `grove.ogg` | Two bamboo strikes, A5 down to E5, 104 ms apart | 630 ms |
| `mist.ogg` | E5 followed by B5 and a quiet B6 overtone | 650 ms |

The masters in `crates/mediad/assets/sounds` are 48 kHz stereo Vorbis. Each uses isolated attacks selected by spectral clarity and separation from neighboring notes. Each was then passed through `room()` and `master()` in `synth_ui.py`, so it rings out in the same small room as the rendered sounds and is as loud (−17 LUFS over its loudest 100 ms). The player plays them as mastered.

The checked-in masters are the source for packaging. Rendering the others with `synth_ui.py` leaves them alone. These presets use the in-app player. They do not add macOS system notification files or change the default sound.

Run `cargo test --locked -p mediad --lib cue::tests` after replacing a master.
