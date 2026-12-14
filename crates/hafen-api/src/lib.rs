//! Hafen's own gRPC API. The files in `proto/` are the source of truth.
//!
//! Rules for `hafen.v1`: additive changes only, never reuse field numbers,
//! breaking changes only in a new package (`hafen.v2`).

/// Package `hafen.v1`.
#[allow(
    missing_debug_implementations,
    unreachable_pub,
    clippy::pedantic,
    reason = "generated code"
)]
pub mod v1 {
    tonic::include_proto!("hafen.v1");
}
