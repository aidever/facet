/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Embeddable on-demand Linux bridge: turns any `facet://` link into an
//! isolated `Xvfb + private pulseaudio + facet-client + selkies` session.

pub mod session;

pub use session::{
    bin_exists, sanitize_key, BridgeConfig, CreateSessionReq, DepsStatus, Resolution,
    SessionManager, SessionView,
};
