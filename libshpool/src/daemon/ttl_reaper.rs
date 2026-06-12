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

/*! The ttl reaper is responsible to reaping sessions which
  have a ttl set. It uses a channel for a mailbox to listen
  for newly woken threads, adds a generation id to session
  names to avoid clobbering fresh session with the same
  session name as a previous session, checks the shell pid
  before killing so a stale timer can never reap a
  same-named replacement session, and uses a min heap
  to schedule wakeups in order to reap threads on time.
*/

use std::{
    cmp,
    collections::{BinaryHeap, HashMap},
    sync::Arc,
    time::Instant,
};

use parking_lot::Mutex;
use tracing::{info, span, warn, Level};

use super::events;
use super::shell;

/// Run the reaper thread loop. Should be invoked in a dedicated
/// thread.
pub fn run(
    new_sess: crossbeam_channel::Receiver<(String, Instant, libc::pid_t)>,
    shells: Arc<Mutex<HashMap<String, Box<shell::Session>>>>,
    events_bus: Arc<events::EventBus>,
) -> anyhow::Result<()> {
    let _s = span!(Level::INFO, "ttl_reaper").entered();

    let mut heap = BinaryHeap::new();
    let mut gen_ids = HashMap::new();

    loop {
        // empty heap loop, just waiting for new sessions to watch
        while heap.is_empty() {
            match new_sess.recv() {
                Ok((session_name, reap_at, child_pid)) => {
                    let gen_id = gen_ids.entry(session_name.clone()).or_insert(0);
                    *gen_id += 1;
                    info!(
                        "scheduling first sess {}:{} to be reaped at {:?}",
                        &session_name, *gen_id, reap_at
                    );
                    heap.push(Reapable { session_name, gen_id: *gen_id, reap_at, child_pid });
                }
                Err(crossbeam_channel::RecvError) => {
                    info!("bailing due to RecvError in empty heap loop");
                    return Ok(());
                }
            }
        }

        while !heap.is_empty() {
            let wake_at = if let Some(reapable) = heap.peek() {
                reapable.reap_at
            } else {
                warn!("no reapable even with heap len {}, should be impossible", heap.len());
                continue;
            };

            crossbeam_channel::select! {
                recv(new_sess) -> new_sess_msg => {
                    match new_sess_msg {
                        Ok((session_name, reap_at, child_pid)) => {
                            let gen_id = gen_ids.entry(session_name.clone()).or_insert(0);
                            *gen_id += 1;
                            info!("scheduling {}:{} to be reaped at {:?}",
                                  &session_name, *gen_id, reap_at);
                            heap.push(Reapable {
                                session_name,
                                gen_id: *gen_id,
                                reap_at,
                                child_pid,
                            });
                        }
                        Err(crossbeam_channel::RecvError) => {
                            info!("bailing due to RecvError");
                            return Ok(())
                        },
                    }
                }
                recv(crossbeam_channel::at(wake_at)) -> _ => {
                    let reapable = heap.pop()
                        .expect("there to be an entry in a non-empty heap");
                    info!("waking up to reap {:?}", reapable);
                    let current_gen = gen_ids.get(&reapable.session_name)
                        .copied().unwrap_or(0);
                    if current_gen != reapable.gen_id {
                        info!("ignoring {}:{} because current gen is {:?}",
                              &reapable.session_name, reapable.gen_id, current_gen);
                        continue;
                    }

                    let _s = span!(Level::INFO, "lock(shells)").entered();
                    let mut shells = shells.lock();
                    if let Some(sess) = shells.get(&reapable.session_name) {
                        // The original session may have died and been replaced
                        // by a fresh session with the same name (which never
                        // bumps the gen counter if it has no ttl of its own),
                        // so make sure this is still the same shell before
                        // killing it.
                        if sess.child_pid != reapable.child_pid {
                            info!("ignoring stale ttl for '{}': session was replaced \
                                   (pid {} != {})",
                                  reapable.session_name, sess.child_pid, reapable.child_pid);
                            continue;
                        }
                        if let Err(e) = sess.kill() {
                            warn!("error trying to kill '{}': {:?}",
                                  reapable.session_name, e);
                        }
                    } else {
                        warn!("tried to kill '{}' but it wasn't in the shells tab",
                              reapable.session_name);
                        continue;
                    }
                    shells.remove(&reapable.session_name);
                    events_bus.publish(&events::Event::SessionRemoved);
                }
            }
        }
    }
}

/// A record in the min heap that we use to track the
/// sessions that need to be cleaned up.
#[derive(Debug)]
struct Reapable {
    session_name: String,
    gen_id: usize,
    reap_at: Instant,
    /// The pid of the shell the ttl was registered for, so that a
    /// same-named replacement session is never reaped by a stale timer.
    child_pid: libc::pid_t,
}

impl cmp::PartialEq for Reapable {
    fn eq(&self, rhs: &Reapable) -> bool {
        self.reap_at == rhs.reap_at
    }
}
impl cmp::Eq for Reapable {}

impl cmp::PartialOrd for Reapable {
    fn partial_cmp(&self, other: &Reapable) -> Option<cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl cmp::Ord for Reapable {
    fn cmp(&self, other: &Reapable) -> cmp::Ordering {
        // flip the ordering to make a min heap
        other.reap_at.cmp(&self.reap_at)
    }
}
