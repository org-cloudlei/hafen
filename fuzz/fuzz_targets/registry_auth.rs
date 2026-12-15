//! The `X-Registry-Auth` header of a pull: lenient base64 (URL-safe or standard, with or
//! without padding) of Moby's `AuthConfig` JSON, and the credentials chosen from it.
//!
//! Input: the header value.

#![no_main]

use hafen_api_docker::images::{AuthConfig, PullRequest};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // A header value reaches the API as lossy UTF-8.
    let header = String::from_utf8_lossy(data);
    if let Ok(config) = AuthConfig::from_header(&header) {
        let _ = config.credentials();
    }
    let query = [("fromImage".to_owned(), "alpine:3.21".to_owned())];
    let _ = PullRequest::from_query(&query, &header);
});
