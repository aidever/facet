/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Command-line use of the control connection, and an example of the SDK:
//!
//! ```text
//! FACET_LINK=facet://... cargo run -p facet-sdk --example facet-ctl -- COMMAND
//!   info | stats | history | logs [N] | profiles | restart|stop|start|close [PROFILE]
//!   tokens | create-token NAME use|view [PROFILE] | revoke-token ID | rotate-token
//!   generate [OS] [PROXY]        prints a fingerprint
//!   launch FINGERPRINT.json ID [PROXY]
//!   check-proxy [PROXY] | open-url URL | delete-profile ID
//! ```

use facet_sdk::{Control, Fingerprint, GenerateOptions, LaunchProfile, Link};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let link = Link::parse(&std::env::var("FACET_LINK")?).ok_or("FACET_LINK is not a valid link")?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize| args.get(i).cloned().unwrap_or_default();
    let opt = |i: usize| args.get(i).cloned().filter(|a| !a.is_empty());
    let c = Control::connect(&link)?;
    let pretty = |v: &dyn erased::Ser| println!("{}", v.json());
    match arg(0).as_str() {
        "info" => pretty(&c.info()?),
        "stats" => pretty(&c.stats()?),
        "history" => println!("{} samples", c.history(0)?.len()),
        "logs" => {
            for l in c.logs(arg(1).parse().unwrap_or(50))? {
                println!("{}", l.1);
            }
        }
        "profiles" => pretty(&c.profiles()?),
        "restart" => c.restart(opt(1).as_deref())?,
        "stop" => c.stop(opt(1).as_deref())?,
        "start" => c.start(opt(1).as_deref())?,
        "close" => c.close(opt(1).as_deref())?,
        "tokens" => pretty(&c.tokens()?),
        "create-token" => pretty(&c.create_token(&arg(1), &arg(2), opt(3).as_deref())?),
        "revoke-token" => c.revoke_token(&arg(1))?,
        "rotate-token" => println!("{}", c.rotate_token()?),
        "generate" => {
            let o = GenerateOptions {
                os: if arg(1).is_empty() { "windows".into() } else { arg(1) },
                proxy: Some(arg(2)).filter(|p| !p.is_empty()),
                geoip: true,
                locale: None,
            };
            let fp = c.generate(&o)?;
            eprintln!("{:?}", fp.summary());
            println!("{}", serde_json::to_string(&fp)?);
        }
        "launch" => {
            let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(arg(1))?)?;
            let p = LaunchProfile { id: arg(2), name: arg(2), fingerprint: Fingerprint::from_json(&v)?, proxy: arg(3), url: String::new() };
            c.launch(&p)?;
        }
        "check-proxy" => pretty(&c.check_proxy(&arg(1))?),
        "open-url" => c.open_url(&arg(1), opt(2).as_deref())?,
        "delete-profile" => c.delete_profile(&arg(1))?,
        other => return Err(format!("unknown command {other:?}").into()),
    }
    Ok(())
}

mod erased {
    pub trait Ser {
        fn json(&self) -> String;
    }
    impl<T: serde::Serialize> Ser for T {
        fn json(&self) -> String {
            serde_json::to_string_pretty(self).unwrap_or_default()
        }
    }
}
