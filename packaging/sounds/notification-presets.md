# Felt, Grove and Mist

These optional notification sounds use three original instrumental takes from Google Lyria 3 Clip. The prompts requested isolated felt piano and harp plucks, bamboo tongue drum strikes, and a felt-damped music box. No chat material or user recordings went into the prompts.

| File | Arrangement | Duration |
| --- | --- | --- |
| `felt.ogg` | A muted D5 attack with a quiet D4 underneath | 300 ms |
| `grove.ogg` | Two bamboo strikes, A5 down to E5, 104 ms apart | 370 ms |
| `mist.ogg` | E5 followed by B5 and a quiet B6 overtone | 520 ms |

The masters in `crates/mediad/assets/sounds` are 48 kHz stereo Vorbis. Each uses isolated attacks selected by spectral clarity and separation from neighboring notes. Short fades at both ends prevent clicks. The stereo offsets keep the mono mix within 0.2 dB of the stereo RMS level. The player normalizes these sounds to −14.5 dBFS peak.

The checked-in masters are the source for packaging. Regenerating the older palette with `generate_lyria.py` leaves them alone. These presets use the in-app player and the synthesis fallbacks in `mediad::cue`. They do not add macOS system notification files or change the default sound.

Run `cargo test --locked -p mediad --lib cue::tests` after replacing a master.
