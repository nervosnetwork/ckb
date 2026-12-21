use super::*;

#[test]
fn visits_are_unique_within_each_pass_and_scratch_is_reused() {
    let mut traversal = Traversal::new(3);
    for _ in 0..2 {
        let mut pass = traversal.begin().unwrap();
        assert!(pass.stack.is_empty());
        for index in [2, 0, 1] {
            assert!(pass.visit(index));
            assert!(!pass.visit(index));
        }
        pass.stack.push(2);
    }
}

#[test]
fn exhausted_generation_cannot_reuse_old_marks() {
    let mut traversal = Traversal::new(1);
    traversal.generation = usize::MAX - 1;
    assert!(traversal.begin().unwrap().visit(0));
    assert!(matches!(traversal.begin(), Err(PackingError::Arithmetic)));
}
