//! The bar's heartbeat: does its work as often as the work itself asks for,
//! and at once when somebody pressed something.

use glib::ControlFlow;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

type Work = Box<dyn FnMut() -> Duration>;

#[derive(Default)]
pub struct Ticker {
    work: RefCell<Option<Work>>,
    next: Cell<Option<glib::SourceId>>,
    stopped: Cell<bool>,
}

impl Ticker {
    /// Does `work` now, and again after the time it returns.
    pub fn start(self: &Rc<Self>, work: impl FnMut() -> Duration + 'static) {
        *self.work.borrow_mut() = Some(Box::new(work));
        self.wake();
    }

    /// Does the work as soon as the main loop gets to it.
    pub fn wake(self: &Rc<Self>) {
        self.every(Duration::ZERO);
    }

    /// For good. The work may call this itself.
    pub fn stop(&self) {
        self.stopped.set(true);
        if let Some(next) = self.next.take() {
            next.remove();
        }
        if let Ok(mut work) = self.work.try_borrow_mut() {
            *work = None;
        }
    }

    fn every(self: &Rc<Self>, period: Duration) {
        if self.stopped.get() {
            return;
        }
        let me = self.clone();
        let source = glib::timeout_add_local(period, move || {
            let this = me.next.take();
            // Busy already if the work runs a main loop of its own.
            let wait = me.work.try_borrow_mut().ok().and_then(|mut work| work.as_mut().map(|work| work()));
            if me.stopped.get() {
                me.stop();
                return ControlFlow::Break;
            }
            let woken = me.next.take();
            if woken.is_some() {
                me.next.set(woken);
                return ControlFlow::Break;
            }
            match wait {
                // The same source again keeps a steady beat.
                Some(wait) if wait == period => {
                    me.next.set(this);
                    ControlFlow::Continue
                }
                Some(wait) => {
                    me.every(wait);
                    ControlFlow::Break
                }
                None => ControlFlow::Break,
            }
        });
        if let Some(old) = self.next.replace(Some(source)) {
            old.remove();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// Runs the main loop for `time` with a ticker doing `work`.
    fn beats(time: Duration, work: impl Fn(&Rc<Ticker>, u32) -> Duration + 'static) -> u32 {
        // Local timeouts always go to the default context: one test at a time.
        static TURN: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
        let _turn = TURN.lock();
        let context = glib::MainContext::default();
        let _owner = context.acquire().unwrap();
        let (ticker, count) = (Rc::new(Ticker::default()), Rc::new(Cell::new(0)));
        let (me, n) = (ticker.clone(), count.clone());
        ticker.start(move || {
            n.set(n.get() + 1);
            work(&me, n.get())
        });
        let end = Instant::now() + time;
        while Instant::now() < end {
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
        ticker.stop();
        count.get()
    }

    #[test]
    fn beats_as_often_as_the_work_asks() {
        let slow = beats(Duration::from_millis(300), |_, _| Duration::from_secs(5));
        assert_eq!(slow, 1, "once at the start, and then it rests");
        let quick = beats(Duration::from_millis(300), |_, _| Duration::from_millis(10));
        assert!((3..=31).contains(&quick), "{quick}");
    }

    #[test]
    fn waking_up_does_not_add_a_second_beat() {
        // Woken from its own work five times: every one of them is one more run.
        let runs = beats(Duration::from_millis(200), |me, n| {
            if n <= 5 {
                me.wake();
                me.wake();
            }
            Duration::from_secs(5)
        });
        assert_eq!(runs, 6);
    }

    #[test]
    fn stops_from_within() {
        let runs = beats(Duration::from_millis(100), |me, n| {
            if n == 3 {
                me.stop();
                me.wake();
            }
            Duration::from_millis(1)
        });
        assert_eq!(runs, 3);
    }
}
