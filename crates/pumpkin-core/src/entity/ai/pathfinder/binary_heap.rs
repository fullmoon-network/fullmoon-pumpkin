use rustc_hash::{FxBuildHasher, FxHashMap};

use pumpkin_util::math::vector3::Vector3;

use crate::entity::ai::pathfinder::node::{Coordinate, Node};

// Binary heap implementation that uses the node's f score as the node's value.
// Uses 1-based flat `Vec<Node>` storage (index 0 is an unused sentinel) and hole-sifting
// to halve `position_map` hash updates during `bubble_up` and `bubble_down`.

#[derive(Debug, Clone)]
pub struct BinaryHeap {
    heap: Vec<Node>,
    position_map: FxHashMap<Vector3<i32>, usize>,
    size: usize,
}

impl BinaryHeap {
    #[must_use]
    pub fn new() -> Self {
        Self {
            heap: vec![Node::default()],
            position_map: FxHashMap::default(),
            size: 0,
        }
    }

    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        let mut heap = Vec::with_capacity(capacity + 1);
        heap.push(Node::default());

        Self {
            heap,
            position_map: FxHashMap::with_capacity_and_hasher(capacity, FxBuildHasher),
            size: 0,
        }
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.size == 0
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.size
    }

    pub fn clear(&mut self) {
        self.heap.truncate(1);
        if self.heap.is_empty() {
            self.heap.push(Node::default());
        }
        self.position_map.clear();
        self.size = 0;
    }

    pub fn insert(&mut self, mut node: Node) {
        self.size += 1;

        if self.heap.len() <= self.size {
            self.heap.resize(self.size * 2, Node::default());
        }

        node.heap_idx = self.size as i32;
        self.heap[self.size] = node;
        self.bubble_up(self.size);
    }

    pub fn pop(&mut self) -> Option<Node> {
        if self.is_empty() {
            return None;
        }

        let mut min_node = self.heap[1];
        min_node.heap_idx = -1;
        self.position_map.remove(&min_node.pos.0);

        if self.size == 1 {
            self.size = 0;
            return Some(min_node);
        }

        let mut last_node = self.heap[self.size];
        last_node.heap_idx = 1;
        self.heap[1] = last_node;
        self.size -= 1;
        self.bubble_down(1);

        Some(min_node)
    }

    #[must_use]
    pub fn peek(&self) -> Option<&Node> {
        if self.is_empty() {
            None
        } else {
            Some(&self.heap[1])
        }
    }

    pub fn change_cost(&mut self, coords: &dyn Coordinate, new_f_score: f32) {
        if let Some(&index) = self.position_map.get(&coords.as_vector3()) {
            let old_f = self.heap[index].f;
            self.heap[index].f = new_f_score;

            if new_f_score < old_f {
                self.bubble_up(index);
            } else if new_f_score > old_f {
                self.bubble_down(index);
            }
        }
    }

    #[inline]
    pub fn contains_pos(&self, pos: Vector3<i32>) -> bool {
        self.position_map.contains_key(&pos)
    }

    pub fn contains(&self, coords: &dyn Coordinate) -> bool {
        self.contains_pos(coords.as_vector3())
    }

    pub fn get_node(&self, coords: &dyn Coordinate) -> Option<&Node> {
        self.position_map
            .get(&coords.as_vector3())
            .map(|&index| &self.heap[index])
    }

    #[inline]
    pub fn update_node_by_pos(&mut self, pos: Vector3<i32>, mut updated: Node) {
        if let Some(&index) = self.position_map.get(&pos) {
            let old_f = self.heap[index].f;
            updated.heap_idx = index as i32;
            self.heap[index] = updated;

            if updated.f < old_f {
                self.bubble_up(index);
            } else if updated.f > old_f {
                self.bubble_down(index);
            }
        }
    }

    pub fn update_node(&mut self, coords: &dyn Coordinate, updated: Node) {
        self.update_node_by_pos(coords.as_vector3(), updated);
    }

    pub fn drain(&mut self) -> Vec<Node> {
        let nodes = self.heap[1..=self.size].to_vec();
        self.clear();
        nodes
    }

    #[must_use]
    pub fn get_heap(&self) -> Vec<Node> {
        self.heap[1..=self.size].to_vec()
    }

    fn bubble_up(&mut self, mut index: usize) {
        let mut node = self.heap[index];
        let node_f = node.f;

        while index > 1 {
            let parent_index = index >> 1;
            let mut parent = self.heap[parent_index];
            if node_f >= parent.f {
                break;
            }
            parent.heap_idx = index as i32;
            self.heap[index] = parent;
            self.position_map.insert(parent.pos.0, index);
            index = parent_index;
        }

        node.heap_idx = index as i32;
        self.heap[index] = node;
        self.position_map.insert(node.pos.0, index);
    }

    fn bubble_down(&mut self, mut index: usize) {
        let mut node = self.heap[index];
        let node_f = node.f;
        let size = self.size;

        loop {
            let left_child = index << 1;
            if left_child > size {
                break;
            }

            let right_child = left_child + 1;
            let mut smallest = index;
            let mut smallest_f = node_f;

            let left_f = self.heap[left_child].f;
            if left_f < smallest_f {
                smallest = left_child;
                smallest_f = left_f;
            }

            if right_child <= size {
                let right_f = self.heap[right_child].f;
                if right_f < smallest_f || (smallest == left_child && right_f == smallest_f) {
                    smallest = right_child;
                }
            }

            if smallest == index {
                break;
            }

            let mut child = self.heap[smallest];
            child.heap_idx = index as i32;
            self.heap[index] = child;
            self.position_map.insert(child.pos.0, index);
            index = smallest;
        }

        node.heap_idx = index as i32;
        self.heap[index] = node;
        self.position_map.insert(node.pos.0, index);
    }
}

impl Default for BinaryHeap {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_util::math::position::BlockPos;

    #[test]
    fn equal_children_choose_the_right_branch_when_removing_the_minimum() {
        let mut heap = BinaryHeap::new();
        for (x, f) in [(0, 0.0), (1, 1.0), (2, 1.0), (3, 2.0)] {
            let mut node = Node::new(BlockPos::new(x, 0, 0));
            node.f = f;
            heap.insert(node);
        }
        let order: Vec<_> = std::iter::from_fn(|| heap.pop())
            .map(|node| node.pos.0.x)
            .collect();
        assert_eq!(order, [0, 2, 1, 3]);
    }
}
