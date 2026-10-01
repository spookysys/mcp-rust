# TODO

- **Let the other backends use `mcp::store::update`.** `mcps/caldav`, `mcps/gdrive`, `mcps/imap`,
  `mcps/browser`, and `mcps/mediacaption` still read a settings file, change what they read, and write
  it back themselves, in `config.rs` and in `offered.rs`. Two such changes that arrive on two request
  threads can read the same value, and the second write drops the first. `mcp::store::update` now holds
  one lock across the whole change, so both land; `mcps/teamup` uses it. Move the others onto it.
