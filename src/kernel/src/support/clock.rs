//! Host-supplied clock; wasm32-unknown-unknown never calls SystemTime::now.
use std::cell::Cell;
thread_local! { static CREATED: Cell<u64> = const { Cell::new(0) }; }
pub(crate) fn now() -> u64 {
    CREATED.with(Cell::get)
}
pub fn with_created<T>(created: u64, call: impl FnOnce() -> T) -> T {
    struct Restore(u64);
    impl Drop for Restore {
        fn drop(&mut self) {
            CREATED.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(CREATED.with(|c| c.replace(created)));
    call()
}

#[cfg(all(test, feature = "protocol-openai"))]
mod tests {
    use super::*;
    #[test]
    fn host_clock_is_nested_synchronous_and_restored_after_unwind() {
        assert_eq!(now(), 0);
        with_created(123, || {
            assert_eq!(now(), 123);
            with_created(456, || assert_eq!(now(), 456));
            assert_eq!(now(), 123);
            let _ = std::panic::catch_unwind(|| with_created(789, || panic!("host failure")));
            assert_eq!(now(), 123);
        });
        assert_eq!(now(), 0);
    }
}
