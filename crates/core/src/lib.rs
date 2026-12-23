//! What every part of the server shares. Parts depend on this crate and never on each other:
//! what one needs from another, it declares as a trait, and the server connects them.

pub mod events;
pub mod http;
pub mod json_store;
