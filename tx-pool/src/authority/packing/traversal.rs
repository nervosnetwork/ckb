//! Reusable DFS storage. Only a begun pass can mark a graph index as visited.

use super::PackingError;

pub(super) struct Traversal {
    marks: Vec<usize>,
    generation: usize,
    pub(super) stack: Vec<usize>,
    #[cfg(test)]
    pub(super) peak_stack: usize,
}

pub(super) struct TraversalPass<'a> {
    marks: &'a mut [usize],
    generation: usize,
    stack: &'a mut Vec<usize>,
    #[cfg(test)]
    peak_stack: &'a mut usize,
}

impl Traversal {
    pub(super) fn new(len: usize) -> Self {
        Self {
            marks: vec![0; len],
            generation: 0,
            stack: Vec::new(),
            #[cfg(test)]
            peak_stack: 0,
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
            #[cfg(test)]
            peak_stack: &mut self.peak_stack,
        })
    }
}

impl TraversalPass<'_> {
    /// Mark `index` on first discovery in this pass and push it onto the DFS
    /// stack, bounding stack size strictly to `O(V)`.
    pub(super) fn push(&mut self, index: usize) -> bool {
        let Some(mark) = self.marks.get_mut(index) else {
            return false;
        };
        if *mark == self.generation {
            return false;
        }
        *mark = self.generation;
        self.stack.push(index);
        #[cfg(test)]
        {
            *self.peak_stack = (*self.peak_stack).max(self.stack.len());
        }
        true
    }

    pub(super) fn pop(&mut self) -> Option<usize> {
        self.stack.pop()
    }
}

#[cfg(test)]
#[path = "../../tests/authority/packing_traversal.rs"]
mod tests;
