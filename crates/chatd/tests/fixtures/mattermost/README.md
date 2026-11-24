Hand-written Mattermost API v4 answers, not recorded from a real server. They follow the shapes in
Mattermost's API documentation (https://api.mattermost.com), including its habit of sending `null`
where a list is empty. `crates/chatd/tests/mattermost.rs` serves them from a local fake.

- `users.json` is not a response: the fake answers `POST /users/ids` from it.
- `posts_<channel>.json` is the newest page; `posts_<channel>_before_<post>.json` the page before it.
- `members_<team>.json` answers `/users/me/teams/<team>/channels/members`.
