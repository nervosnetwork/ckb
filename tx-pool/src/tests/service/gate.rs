use super::*;
use std::sync::Barrier;

pub(crate) struct LaneReservation {
    gate: Arc<RequestGate>,
    lane: AdmissionLane,
}

impl Drop for LaneReservation {
    fn drop(&mut self) {
        self.gate
            .lane_counter(self.lane)
            .fetch_add(1, Ordering::SeqCst);
    }
}

impl RequestGate {
    pub(crate) fn ordinary_available(&self) -> usize {
        self.ordinary.load(Ordering::SeqCst)
    }

    pub(crate) fn read_available(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    pub(crate) fn try_reserve_ordinary(self: &Arc<Self>) -> Option<LaneReservation> {
        self.try_acquire_slot(AdmissionLane::Ordinary)
            .then(|| LaneReservation {
                gate: Arc::clone(self),
                lane: AdmissionLane::Ordinary,
            })
    }

    pub(crate) fn try_reserve_read(self: &Arc<Self>) -> Option<LaneReservation> {
        self.try_acquire_slot(AdmissionLane::Read)
            .then(|| LaneReservation {
                gate: Arc::clone(self),
                lane: AdmissionLane::Read,
            })
    }
}

#[test]
fn inflight_zero_observes_reclaimed_lane_permits() {
    const ITERATIONS: usize = 512;
    let gate = RequestGate::new(1, 1);
    gate.open();

    let start = Arc::new(Barrier::new(2));
    let done = Arc::new(Barrier::new(2));
    let observer_gate = Arc::clone(&gate);
    let observer_start = Arc::clone(&start);
    let observer_done = Arc::clone(&done);

    let observer = std::thread::spawn(move || {
        for _ in 0..ITERATIONS {
            for lane in [
                AdmissionLane::Ordinary,
                AdmissionLane::Read,
                AdmissionLane::CallbackRead,
            ] {
                observer_start.wait();
                while observer_gate.inflight() != 0 {
                    std::hint::spin_loop();
                }
                match lane {
                    AdmissionLane::Ordinary => assert_eq!(
                        observer_gate.ordinary_available(),
                        1,
                        "ordinary lane permit must be reclaimed before inflight drops to zero"
                    ),
                    AdmissionLane::Read => assert_eq!(
                        observer_gate.read_available(),
                        1,
                        "read lane permit must be reclaimed before inflight drops to zero"
                    ),
                    AdmissionLane::CallbackRead => assert_eq!(
                        observer_gate.callback_reads.load(Ordering::SeqCst),
                        1,
                        "callback read permit must be reclaimed before inflight drops to zero"
                    ),
                }
                observer_done.wait();
            }
        }
    });

    for _ in 0..ITERATIONS {
        for lane in [
            AdmissionLane::Ordinary,
            AdmissionLane::Read,
            AdmissionLane::CallbackRead,
        ] {
            let permit = gate.try_admit(lane).expect("lane permit is available");
            assert_eq!(gate.inflight(), 1);
            start.wait();
            drop(permit);
            done.wait();
        }
    }

    observer.join().expect("observer thread completed cleanly");
}
