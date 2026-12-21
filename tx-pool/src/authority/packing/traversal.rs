//! Reusable DFS storage. Only a begun pass can mark a graph index as visited.

use super::PackingError;

pub(super) struct Traversal {
    marks: Vec<usize>,
    generation: usize,
    pub(super) stack: Vec<usize>,
}

pub(super) struct TraversalPass<'a> {
    marks: &'a mut [usize],
    generation: usize,
    pub(super) stack: &'a mut Vec<usize>,
}

impl Traversal {
    pub(super) fn new(len: usize) -> Self {
        Self {
            marks: vec![0; len],
            generation: 0,
            stack: Vec::new(),
        }
    }

    pub(super) fn begin(&mut self) -> Result<TraversalPass<'_>, PackingError> {
        self.stack.clear();
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or(PackingError::Arithmetic)?;
        Ok(TraversalPass {
            marks: &mut self.marks,
            generation: self.generation,
            stack: &mut self.stack,
        })
    }
}

impl TraversalPass<'_> {
    /// Whether this is the first visit to a compiled graph index in this pass.
    #[expect(
        clippy::indexing_slicing,
        reason = "Traversal storage is sized to the compiled graph supplying these indices."
    )]
    pub(super) fn visit(&mut self, index: usize) -> bool {
        let mark = &mut self.marks[index];
        if *mark == self.generation {
            return false;
        }
        *mark = self.generation;
        true
    }
}

#[cfg(test)]
#[path = "../../tests/authority/packing_traversal.rs"]
mod tests;
