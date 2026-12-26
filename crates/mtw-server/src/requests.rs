//! How many requests run at once, overall and for each connection.
//!
//! The event loop serves every connection, so it must never wait for a slot.
//! A request takes a place in its connection's line and does the waiting in
//! its own task. A connection only competes for the shared slots with the
//! requests it is allowed to run, so one that sends hundreds leaves room for
//! the rest, and one whose line is full is told so.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Requests running at once; `MTW_MAX_INFLIGHT_REQUESTS` overrides it.
const DEFAULT_MAX_RUNNING: usize = 256;
/// Of those, how many may belong to one connection;
/// `MTW_MAX_INFLIGHT_PER_CONNECTION` overrides it.
const DEFAULT_MAX_PER_CONNECTION: usize = 32;
/// Requests one connection may have running or waiting.
const MAX_LINE: usize = 1024;

pub struct RequestSlots {
    all: Arc<Semaphore>,
    per_connection: usize,
    max_line: usize,
    lines: HashMap<String, Arc<Line>>,
}

struct Line {
    slots: Arc<Semaphore>,
    length: AtomicUsize,
}

/// A request's place in its connection's line.
pub struct Ticket {
    all: Arc<Semaphore>,
    line: Arc<Line>,
}

/// Held while a request runs.
pub struct Running {
    _shared: OwnedSemaphorePermit,
    _own: OwnedSemaphorePermit,
    _ticket: Ticket,
}

impl RequestSlots {
    pub fn from_env() -> Self {
        Self::new(
            env_limit("MTW_MAX_INFLIGHT_REQUESTS", DEFAULT_MAX_RUNNING),
            env_limit(
                "MTW_MAX_INFLIGHT_PER_CONNECTION",
                DEFAULT_MAX_PER_CONNECTION,
            ),
            MAX_LINE,
        )
    }

    fn new(all: usize, per_connection: usize, max_line: usize) -> Self {
        Self {
            all: Arc::new(Semaphore::new(all)),
            per_connection,
            max_line,
            lines: HashMap::new(),
        }
    }

    /// Put a request in line. `None` when the connection's line is full.
    pub fn enter(&mut self, conn_id: &str) -> Option<Ticket> {
        let line = self.lines.entry(conn_id.to_string()).or_insert_with(|| {
            Arc::new(Line {
                slots: Arc::new(Semaphore::new(self.per_connection)),
                length: AtomicUsize::new(0),
            })
        });
        if line.length.fetch_add(1, Ordering::Relaxed) >= self.max_line {
            line.length.fetch_sub(1, Ordering::Relaxed);
            return None;
        }
        Some(Ticket {
            all: self.all.clone(),
            line: line.clone(),
        })
    }

    /// Drop a closed connection's line. What is running ends; what waits
    /// never starts, since nobody is left to read the answer.
    pub fn leave(&mut self, conn_id: &str) {
        if let Some(line) = self.lines.remove(conn_id) {
            line.slots.close();
        }
    }
}

impl Ticket {
    /// Wait for the request's turn. `None` when its connection is gone.
    pub async fn turn(self) -> Option<Running> {
        let own = self.line.slots.clone().acquire_owned().await.ok()?;
        let shared = self.all.clone().acquire_owned().await.ok()?;
        // It may have left while this waited for a shared slot.
        if self.line.slots.is_closed() {
            return None;
        }
        Some(Running {
            _shared: shared,
            _own: own,
            _ticket: self,
        })
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.line.length.fetch_sub(1, Ordering::Relaxed);
    }
}

fn env_limit(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    async fn turn_soon(ticket: Ticket) -> Option<Running> {
        tokio::time::timeout(Duration::from_millis(100), ticket.turn())
            .await
            .ok()
            .flatten()
    }

    #[tokio::test]
    async fn a_busy_connection_leaves_room_for_the_others() {
        let mut slots = RequestSlots::new(4, 2, 100);
        let mut running = Vec::new();
        for _ in 0..2 {
            running.push(turn_soon(slots.enter("busy").unwrap()).await.unwrap());
        }
        assert!(turn_soon(slots.enter("busy").unwrap()).await.is_none());
        assert!(turn_soon(slots.enter("other").unwrap()).await.is_some());

        running.pop();
        assert!(turn_soon(slots.enter("busy").unwrap()).await.is_some());
    }

    #[tokio::test]
    async fn a_full_line_refuses_until_a_place_frees() {
        let mut slots = RequestSlots::new(4, 1, 2);
        let first = slots.enter("c").unwrap();
        let second = slots.enter("c").unwrap();
        assert!(slots.enter("c").is_none());
        assert!(slots.enter("d").is_some());
        drop(second);
        assert!(slots.enter("c").is_some());
        drop(first);
    }

    #[tokio::test]
    async fn requests_of_a_gone_connection_never_start() {
        let mut slots = RequestSlots::new(1, 2, 100);
        let running = turn_soon(slots.enter("a").unwrap()).await.unwrap();
        // One waits for a shared slot, one for a slot of its connection.
        let mut waiting = Vec::new();
        for _ in 0..2 {
            waiting.push(tokio::spawn(slots.enter("a").unwrap().turn()));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        slots.leave("a");
        drop(running);
        for task in waiting {
            assert!(task.await.unwrap().is_none());
        }
        assert!(turn_soon(slots.enter("b").unwrap()).await.is_some());
    }
}
