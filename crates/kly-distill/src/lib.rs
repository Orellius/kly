pub mod output;
pub mod ssrf;
pub mod web;

pub use output::{
    compact_build_output, contains_ignore_ascii_case, smart_digest, smart_digest_clean,
    strip_ansi, truncate_utf8_safe, DigestResult,
};
pub use ssrf::{validate_ip, validate_url_and_resolve};
pub use web::{fetch_url, FetchOptions, FetchResponse};
