Sanitized samples of what Yoto sends, shaped after yoto_api 4.5.1's parsers.
No real tokens, device ids, names or account data: ids are `player-1`,
`player-2`, tokens are `fake-*`. When upstream changes a payload, update the
sample here and let the contract tests in `tests/wire.rs` show which
assumption broke.
