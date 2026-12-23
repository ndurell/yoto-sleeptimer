//! Everything that knows about Yoto: URLs, the broker, topic names, JSON
//! field names, and the OAuth token requests. The rest of the program only sees
//! "player started playing", "a timer is running" and "set a sleep timer".
//! When Yoto changes something, this is the module to patch.
pub mod api;
pub mod auth;
pub mod endpoints;
pub mod models;
pub mod mqtt;
