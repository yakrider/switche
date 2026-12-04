#![allow (non_snake_case)]


// The status-bar side of the pipe story .. external tools (dusky, krusty, ..) push "key -> text"
// .. values in here, and the bar's pipe-cells render whatever key they were configured with.
//
// Note that this is deliberately a SEPARATE pipe from the krusty command pipe: the command pipe
// .. drives switche actions, whereas this one only ever carries display values .. so a buggy (or
// .. malicious) status pusher can never trigger an action.
//
// Values are last-write-wins and are kept until overwritten .. pushers are expected to push on
// .. change (and optionally heartbeat). A cell can opt into dimming when its value goes stale.


use std::collections::HashMap;
use std::sync::{LazyLock, RwLock};
use std::thread;
use std::time::Instant;

use serde::Deserialize;
use tracing::{debug, warn};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{PIPE_ACCESS_INBOUND, ReadFile};
use windows::Win32::System::Pipes::{
    CreateNamedPipeW, ConnectNamedPipe, DisconnectNamedPipe, PIPE_TYPE_MESSAGE, PIPE_READMODE_MESSAGE,
    PIPE_WAIT, PIPE_REJECT_REMOTE_CLIENTS
};


pub const STATUS_PIPE_NAME : &str = r"\\.\pipe\switche_status_pipe";

/// a sanity cap on the number of distinct keys a pusher can register
const MAX_KEYS : usize = 256;


/// the message a pusher sends ..
///   {"cells": {"dusky.gamma": "Night"}}                              .. value with no tooltip
///   {"cells": {"krusty.bs": {"text": "08/19", "tip": "Sat, .."}}}    .. value with a tooltip
#[derive (Debug, Deserialize)]
struct StatusMsg {
    cells : HashMap <String, CellVal>,
}

#[derive (Debug, Deserialize)]
#[serde (untagged)]
enum CellVal {
    Text (String),
    Rich { text: String, #[serde (default)] tip: Option <String> },
}

impl CellVal {
    fn into_parts (self) -> (String, Option <String>) {
        match self {
            CellVal::Text (text) => (text, None),
            CellVal::Rich { text, tip } => (text, tip),
        }
    }
}


/// one looked-up value, with how long ago it arrived (for the cell's optional staleness check)
pub use crate::status_bar::PipeValue;


struct Entry {
    text : String,
    tip  : Option <String>,
    at   : Instant,
}

static VALUES : LazyLock <RwLock <HashMap <String, Entry>>> = LazyLock::new (|| RwLock::new (HashMap::new()));


pub fn lookup (key:&str) -> Option <PipeValue> {
    let values = VALUES.read().unwrap();
    values.get (key) .map (|e| PipeValue { text: e.text.clone(), tip: e.tip.clone(), age: e.at.elapsed() })
}


fn apply_msg (msg:StatusMsg) {
    if msg.cells.is_empty() { return }
    let n_cells = msg.cells.len();
    {
        let mut values = VALUES.write().unwrap();
        for (key, val) in msg.cells {
            if values.len() >= MAX_KEYS && !values.contains_key (&key) {
                warn! ("[status-pipe] too many keys .. ignoring '{}'", key);
                continue
            }
            let (text, tip) = val.into_parts();
            values.insert (key, Entry { text, tip, at: Instant::now() });
        }
    }
    debug! ("[status-pipe] updated {} cell(s) .. refreshing", n_cells);
    crate::switche::request_status_refresh();
}


pub fn start_pipe_processor () {

    thread::spawn (move || { unsafe {

        let pipe_name_w : Vec <u16> = STATUS_PIPE_NAME.encode_utf16() .chain (std::iter::once(0)) .collect();
        let pipe_name_w = PCWSTR (pipe_name_w.as_ptr());

        let pipe = CreateNamedPipeW (
            pipe_name_w,
            PIPE_ACCESS_INBOUND,
            PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            16,      // Max instances
            0,       // Out buffer size
            4096,    // In buffer size
            0,       // Default timeout
            None,
        );
        if pipe == INVALID_HANDLE_VALUE {
            warn! ("[status-pipe] could not create the pipe .. status values won't be available");
            return;
        }

        loop {
            let res = ConnectNamedPipe (pipe, None);
            if res.is_ok() || GetLastError() == ERROR_PIPE_CONNECTED {
                // note that we parse inline rather than spawning per message .. applying a push is
                // .. just a hashmap insert, so there is nothing to keep the accept loop waiting on
                let mut buffer = [0u8; 4096];
                let mut bytes_read = 0;
                if ReadFile ( pipe, Some (&mut buffer), Some (&mut bytes_read), None ) .is_ok() {
                    let bytes = &buffer [..bytes_read as usize];
                    match serde_json::from_slice::<StatusMsg> (bytes) {
                        Ok (msg)  => apply_msg (msg),
                        Err (err) => debug! ("[status-pipe] ignoring unparseable message ({})", err),
                    }
                }
            }
            let _ = DisconnectNamedPipe (pipe);
        }

    } } );
}
