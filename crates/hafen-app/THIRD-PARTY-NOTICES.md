# Third-party notices: MPL-2.0 components

Hafen is Apache-2.0. Two dependencies of GPUI 0.3.0 (the UI framework, Apache-2.0) are licensed
under the [Mozilla Public License 2.0](https://www.mozilla.org/en-US/MPL/2.0/). Both are used
unmodified; `deny.toml` allows exactly these versions and no other MPL-2.0 code.

| Crate | Version | How it is used | Source |
|---|---|---|---|
| `option-ext` | 0.2.0 | Compiled into the app (via `dirs` → `zed-font-kit`, GPUI's macOS text system) | <https://crates.io/crates/option-ext/0.2.0>, <https://github.com/soc/option-ext> |
| `cbindgen` | 0.28.0 | Build tool only: generates a C header for GPUI's Metal shaders while compiling; not part of the binary | <https://crates.io/crates/cbindgen/0.28.0>, <https://github.com/mozilla/cbindgen> |

The exact source of each version is the `.crate` archive on crates.io (its checksum is pinned in
`Cargo.lock`). Any modification to these files would have to be published under MPL-2.0.
