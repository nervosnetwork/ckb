#[cfg(test)]
mod tests_monotonic {
    use crate::{Duration, ManualMonoClock, MonoClock};

    #[test]
    fn manual_monotonic_clock_advances_only_when_requested() {
        let clock = ManualMonoClock::new();
        let initial = clock.now();

        assert_eq!(clock.now(), initial);
        clock.advance(Duration::from_secs(1));
        assert_eq!(clock.now(), initial + Duration::from_secs(1));
    }

    #[test]
    fn cloned_manual_monotonic_clocks_share_time() {
        let clock = ManualMonoClock::new();
        let clone = clock.clone();
        let initial = clock.now();

        clone.advance(Duration::from_millis(1));
        assert_eq!(clock.now(), initial + Duration::from_millis(1));
    }
}
