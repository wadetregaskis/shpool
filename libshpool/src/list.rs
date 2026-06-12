// Copyright 2023 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::{io, path::PathBuf};

use anyhow::Context;
use shpool_protocol::{ConnectHeader, ListReply};

use crate::{protocol, protocol::ClientResult};

pub fn run(socket: PathBuf, json_output: bool) -> anyhow::Result<()> {
    let mut client = match protocol::Client::new(socket) {
        Ok(ClientResult::JustClient(c)) => c,
        Ok(ClientResult::VersionMismatch { warning, client }) => {
            eprintln!("warning: {warning}, try restarting your daemon");
            client
        }
        Err(err) => {
            let io_err = err.downcast::<io::Error>()?;
            if io_err.kind() == io::ErrorKind::NotFound {
                eprintln!("could not connect to daemon");
            }
            return Err(io_err).context("connecting to daemon");
        }
    };

    client.write_connect_header(ConnectHeader::List).context("sending list connect header")?;
    let reply: ListReply = client.read_reply().context("reading reply")?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    } else {
        // Pad the header to the same width as the names (counting chars,
        // not bytes, so multibyte names don't skew the column), otherwise
        // the STATUS column ends up at a different tab stop than the
        // header's.
        let name_header = "NAME";
        let col_width = reply
            .sessions
            .iter()
            .map(|s| s.name.chars().count())
            .chain([name_header.chars().count()])
            .max()
            .unwrap_or(0);

        println!("{name_header:<col_width$}\tSTATUS");
        for session in reply.sessions.iter() {
            let pad = col_width.saturating_sub(session.name.chars().count());
            println!("{}{}\t{}", session.name, " ".repeat(pad), session.status);
        }
    }

    Ok(())
}
