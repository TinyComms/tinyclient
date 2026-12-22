# Encrypted start over

Required recorded real-app scenario, with isolated profiles and invented accounts:

1. Sign in Ada and Bea. Send a message each way in an encrypted direct conversation, and have
   both in an encrypted channel. Ada has not marked Bea as verified.
2. Close Bea's app and throw its profile away without signing out. Sign in as Bea in a new
   profile. Encryption in the server's settings says to approve this device from another one.
3. Press "I don't have my other device", then "Remove and set up". The page says this device is set
   up.
4. Touch nothing in Ada's app. Within 90 seconds Ada's direct conversation and channel each show one
   line, "Your safety number with Bea changed. They're using a new device."
5. Bea sends a new message in both. Ada reads it. Ada replies and Bea reads it.
6. Sign in a new person, Cyd, who joins the channel. Cyd can read what is sent after joining: Bea's
   change does not hold up anyone else.
7. Repeat 1 to 3 with Bea marked verified by Ada first. Bea is not let in until Ada presses "Accept
   new identity" in Encryption.

On the base, step 3 has no button, and step 4 waits until Ada finds "Accept new identity".

No driver exists yet for two isolated accounts with a lost profile, so nothing here has been
recorded on any platform. Keep the pull request a draft until the drivers and recordings exist.
Step 7 past its first half and steps 3 to 5 are covered by chatd's tests against an in-process
server with real MLS devices (`someone_who_starts_over_...`, `someone_verified_who_starts_over_...`).
