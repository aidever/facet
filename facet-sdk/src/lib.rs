/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Client library for facet-server, for embedding the Facet in other
//! programs.
//!
//! - [`Control`]: one server's control connection: monitoring (CPU, memory,
//!   disk, network, browser), launching a profile (the server restarts its
//!   browser with the profile's fingerprint and proxy), making
//!   fingerprints, checking proxies, logs.
//! - [`Store`]: profiles (fingerprint, proxy, start page, notes), servers
//!   and settings kept as JSON files on this computer.
//! - [`viewer`]: viewer windows (the `facet-client` program).
//! - [`Manager`]: all of the above together, as the manager app uses it.
//! - `controller` (feature `controller`): the same as a local HTTP API,
//!   for other languages (`facet-client core`).
//!
//! ```no_run
//! use facet_sdk::{Manager, GenerateOptions};
//! let m = Manager::open_default()?;
//! let server = m.store().add_server("tokyo", "facet://TOKEN@HOST:7878?cert=...")?;
//! let o = GenerateOptions { os: "windows".into(), proxy: Some("socks5://10.0.0.2:1080".into()), geoip: true, ..Default::default() };
//! let profile = m.generate_profile(&server.id, &o, "shop 1", "https://example.com")?;
//! m.launch(&profile.id, Some(&server.id), true)?; // opens a viewer window
//! println!("{:.0}% CPU", m.control(&server.id)?.stats()?.cpu);
//! # Ok::<(), facet_sdk::Error>(())
//! ```

pub mod conn;
pub mod control;
#[cfg(feature = "controller")]
pub mod controller;
mod error;
pub mod fingerprint;
pub mod manager;
pub mod store;
pub mod viewer;
pub mod workspace;

/// This library's version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub use control::{BrowserState, Control, DataArchive, GenerateOptions, LaunchProfile, ProxyCheck, RemoteProfile, ServerInfo, Stats, TokenInfo};
pub use error::{Error, Result};
pub use fingerprint::{Fingerprint, Summary};
pub use manager::{Manager, SyncStatus, ViewerInfo};
pub use facet_proto::Link;
pub use store::{DataSnapshot, Profile, Server, Settings, Store, SyncSettings, ViewerOptions};
