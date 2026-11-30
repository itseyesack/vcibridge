// SPDX-License-Identifier: Apache-2.0
//! Android pass-thru client (spec: android/spec/PROTOCOL.md).
//!
//! * [`wire`]: the session protocol, shared with implementers.
//! * [`client`]: typed calls over a session socket.
//! * `c_api` (feature `c-api`): the J2534-1 v04.04 C functions
//!   (`PassThruOpen` …) that an app links or `dlopen`s as `libpassthru.so`.
#![allow(non_snake_case, non_camel_case_types, clippy::missing_safety_doc)]

pub mod client;
pub mod wire;

#[cfg(feature = "c-api")]
pub mod c_api;
