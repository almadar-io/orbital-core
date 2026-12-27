//! The requests a client kernel has out (EXEC-CONC-8). Each is posted when it is made and carries its place: the client
//! kernel that numbers it, its number, and the lowest number still unanswered. A session lives in one kernel, so a place
//! counts the requests to that kernel alone: the server has one count, the kernel that keeps the browser's rows another.
//! Each runs its own in that order; the answers of both fold in the one order the requests were posted, and an answer
//! that comes early waits for the ones before it.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::jobs::Ask;
use crate::client::http::BridgeError;
use crate::effects::response::{EventRequest, EventResponse, LegResidence, MountSeed, RequestPlace};
use crate::kernel::{ByResidence, OpId};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};

/// A host's answer to one post: its response, or why there is none.
pub(super) type Answer = Result<EventResponse, BridgeError>;

/// What a request is for.
pub(super) enum Purpose {
    /// Input `input`'s job folds the answer.
    Job { input: u64, ask: Ask },
    /// It releases `traits` a page left: nothing folds from its answer.
    Release { traits: Vec<String> },
    /// It sets the session up again ([`Revival`]).
    Reseed { fold_only_on_success: bool },
    /// It only tells the host that earlier requests are not coming. Frames one of them left missing are asked for by the
    /// input whose fold finds the gap.
    Tell,
    /// It says whether the page is out of sight (EXEC-DIST-9).
    Sight,
}

impl Purpose {
    /// Whether its answer folds, and so has a turn; the others wait for none and hold none back.
    pub(super) fn folds(&self) -> bool {
        match self {
            Purpose::Job { .. } | Purpose::Reseed { .. } => true,
            Purpose::Release { .. } | Purpose::Tell | Purpose::Sight => false,
        }
    }
}

/// One request, kept while it is out so it can be made again after the session is revived.
pub(super) struct Request {
    /// The kernel it goes to ([`crate::embed::EmbeddedKernel::leg_destination`]).
    pub(super) to: LegResidence,
    pub(super) orbital: String,
    pub(super) leg: Box<EventRequest>,
    pub(super) op: Option<OpId>,
    pub(super) purpose: Purpose,
    /// How often it may still be made again; `None` until a revival made it again once.
    pub(super) retries: Option<u32>,
}

/// A request that is out.
pub(super) struct Sent {
    pub(super) ask: u64,
    pub(super) request: Request,
    pub(super) sent_ns: Option<u64>,
    /// The `(trait, event)` it is traced as.
    pub(super) target: Option<(String, String)>,
    /// Its number among the requests to its kernel.
    number: u64,
    /// The lowest unanswered number it named when the host took it; `None` while the host has not.
    floor: Option<u64>,
    /// Its answer came and waits for its turn to fold.
    answered: bool,
}

/// The count of the requests to one kernel.
struct Lane {
    /// The name its numbers are counted under: one host process runs several client kernels over its life, and each count
    /// starts at 1.
    by: String,
    last: u64,
    /// The numbers the host may never have received, with their orbitals, until an answer proves it was told: a request
    /// tells it of every loss below its floor.
    lost: BTreeMap<u64, String>,
    /// The last [`Purpose::Tell`] was lost too, so the host may be out of reach: making it again at once could fail for
    /// ever. What shows that it may be reached again wakes it: a live stream that opens or a frame on one
    /// ([`Requests::heard`]), or the answer to any other request, a held one's own at the latest when its transport gives
    /// up. A request the page makes meanwhile tells of the loss itself.
    told_in_vain: bool,
}

impl Default for Lane {
    fn default() -> Self {
        static COUNTS: AtomicUsize = AtomicUsize::new(0);
        let by = format!("{}:{}", crate::kernel::live_boot_id(), COUNTS.fetch_add(1, Ordering::Relaxed));
        Self { by, last: 0, lost: BTreeMap::new(), told_in_vain: false }
    }
}

/// The requests of one client kernel.
#[derive(Default)]
pub(super) struct Requests {
    lanes: ByResidence<Lane>,
    posted: u64,
    /// Those out, in the order they were posted, whichever kernel they went to.
    pub(super) out: BTreeMap<u64, Sent>,
}

impl Requests {
    fn unanswered(&self, to: LegResidence) -> impl Iterator<Item = &Sent> {
        self.out.values().filter(move |sent| !sent.answered && sent.request.to == to)
    }

    /// The lowest number the kernel at `to` still owes an answer.
    fn floor(&self, to: LegResidence) -> Option<u64> {
        self.unanswered(to).map(|sent| sent.number).next()
    }

    /// Post `request` in the next place; where it stands among all that were posted.
    pub(super) fn post(&mut self, ask: u64, request: Request, sent_ns: Option<u64>, target: Option<(String, String)>) -> (u64, &Sent) {
        let lane = self.lanes.get_mut(request.to);
        lane.last += 1;
        self.posted += 1;
        let sent = Sent { ask, request, sent_ns, target, number: lane.last, floor: None, answered: false };
        (self.posted, self.out.entry(self.posted).or_insert(sent))
    }

    /// The host takes the request `ask` to send it: the place it names.
    pub(super) fn taken(&mut self, ask: u64) -> Option<RequestPlace> {
        let to = self.out.values().find(|sent| sent.ask == ask)?.request.to;
        let floor = self.floor(to)?;
        let sent = self.out.values_mut().find(|sent| sent.ask == ask)?;
        sent.floor = Some(floor);
        Some(RequestPlace { by: self.lanes.get(to).by.clone(), number: sent.number, floor })
    }

    /// The request whose answer folds next.
    pub(super) fn folds_next(&self) -> Option<u64> {
        self.out.iter().find(|(_, sent)| sent.request.purpose.folds()).map(|(posted, _)| *posted)
    }

    /// The answer to `ask` came: where the request it answers stands, `None` when nothing waits for it.
    pub(super) fn arrived(&mut self, ask: u64, answer: &Answer) -> Option<u64> {
        let (posted, sent) = self.out.iter_mut().find(|(_, sent)| sent.ask == ask && !sent.answered)?;
        sent.answered = true;
        let lane = self.lanes.get_mut(sent.request.to);
        let lost = !matches!(answer, Ok(_) | Err(BridgeError::SessionEnded(_)));
        lane.told_in_vain = lost && matches!(sent.request.purpose, Purpose::Tell);
        if lost {
            lane.lost.insert(sent.number, sent.request.orbital.clone());
        } else if let Some(floor) = sent.floor {
            lane.lost = lane.lost.split_off(&floor);
        }
        Some(*posted)
    }

    /// The server was heard from outside an answer: the live stream is its.
    pub(super) fn heard(&mut self) {
        self.lanes.get_mut(LegResidence::Server).told_in_vain = false;
    }

    /// The latest loss that later requests wait on at their kernel and no request out tells it of: that kernel, and the
    /// lost request's orbital.
    pub(super) fn untold(&self) -> Option<(LegResidence, String)> {
        self.lanes.each().into_iter().find_map(|(to, lane)| self.untold_in(to, lane).map(|orbital| (to, orbital)))
    }

    fn untold_in(&self, to: LegResidence, lane: &Lane) -> Option<String> {
        if lane.told_in_vain {
            return None;
        }
        // With none out, none waits: the next request's own floor is past every loss.
        let floor = self.floor(to)?;
        // One the host has yet to take will name a floor past every loss known now.
        let told = self.unanswered(to).map(|sent| sent.floor.unwrap_or(floor)).max()?;
        lane.lost.range(..floor).next_back().filter(|(number, _)| **number >= told).map(|(_, orbital)| orbital.clone())
    }

    /// The request out to the kernel at `to` that mounts all of `seeds` on `orbital`: a host that ended the session before
    /// it has it again after it. No seeds ask only for a session, which any mount sets up.
    fn mounting(&self, to: LegResidence, orbital: &str, seeds: &[MountSeed]) -> Option<u64> {
        let mounts = |sent: &Sent| {
            sent.request.to == to
                && sent.request.leg.mount.as_ref().is_some_and(|mount| (seeds.is_empty() || sent.request.orbital == orbital) && seeds.iter().all(|seed| mount.contains(seed)))
        };
        self.out.iter().find(|(_, sent)| mounts(sent)).map(|(posted, _)| *posted)
    }
}

/// The session of one kernel being set up again after it refused a request as `SESSION_ENDED` (EXEC-DIST-19): one for
/// every request refused meanwhile. What is made for that kernel while it runs needs the session too, so it goes out
/// after them.
#[derive(Default)]
pub(super) struct Revival {
    /// The mounts that set it up and are not folded yet, each with the orbital it sets up: reseed legs, or a page's own mount
    /// that was already out behind the refused request.
    pub(super) mounts: BTreeMap<u64, String>,
    /// The orbitals set up or being set up.
    pub(super) orbitals: BTreeSet<String>,
    /// The refused requests, in the order they were made, with the host's reason.
    pub(super) refused: Vec<(Request, String)>,
    /// What was made since.
    pub(super) made: Vec<Request>,
    pub(super) retries: u32,
    /// Why the session could not be set up.
    pub(super) failed: Option<BridgeError>,
}

impl Revival {
    /// Whether the mount of `seeds` on `orbital`, at the kernel at `to`, is still to be posted: not when this revival posted
    /// it, nor when a request already out makes the same mount.
    pub(super) fn needs(&mut self, requests: &Requests, to: LegResidence, orbital: &str, seeds: &[MountSeed]) -> bool {
        if self.orbitals.contains(orbital) || (seeds.is_empty() && !self.orbitals.is_empty()) {
            return false;
        }
        self.orbitals.insert(orbital.to_string());
        match requests.mounting(to, orbital, seeds) {
            Some(posted) => {
                self.mounts.insert(posted, orbital.to_string());
                false
            }
            None => true,
        }
    }
}
