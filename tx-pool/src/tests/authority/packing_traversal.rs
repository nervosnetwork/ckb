use super::*;

#[test]
fn pushes_are_unique_within_each_pass_and_scratch_is_reused() {
    let mut traversal = Traversal::new(3);
    for _ in 0..2 {
        let mut pass = traversal.begin().unwrap();
        assert_eq!(pass.pop(), None);
        for index in [2, 0, 1] {
            assert!(pass.push(index));
            assert!(!pass.push(index));
        }
        assert!(!pass.push(3));
        assert_eq!(pass.pop(), Some(1));
        assert_eq!(pass.pop(), Some(0));
        // Leave one item on the stack to confirm the next pass clears it.
    }
    assert!(traversal.stack.capacity() <= 8);
}

#[test]
fn exhausted_generation_cannot_reuse_old_marks() {
    let mut traversal = Traversal::new(1);
    traversal.generation = usize::MAX - 1;
    assert!(traversal.begin().unwrap().push(0));
    assert!(matches!(traversal.begin(), Err(PackingError::Arithmetic)));
}
