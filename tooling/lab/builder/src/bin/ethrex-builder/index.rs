//! Compressed radix tree scoped to one parent and execution environment.
//! A chain of nested checkpoints shares one label. Only a disagreement
//! between two orders creates a fork. Arena indices avoid recursive drops.
use super::flashbots::OrderId;
use std::sync::Arc;

type Children = ahash::HashMap<OrderId, usize>;

struct Edge<T> {
    // Includes the first order, also used as the parent's routing key.
    label: Vec<OrderId>,
    // Ordered by absolute depth. A query may end or diverge within the edge.
    checkpoints: Vec<(usize, Arc<T>)>,
    children: Children,
}

fn common(a: &[OrderId], b: &[OrderId]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

pub struct Index<T> {
    root: Children,
    edges: Vec<Edge<T>>,
}

impl<T> Index<T> {
    pub fn new() -> Self {
        Self {
            root: Children::default(),
            edges: Vec::new(),
        }
    }

    pub fn insert(&mut self, ids: &[OrderId], state: Arc<T>) {
        assert!(!ids.is_empty());
        let mut depth = 0;
        let mut parent: Option<usize> = None;
        loop {
            let next = self.edges.len();
            let children = match parent {
                Some(i) => &mut self.edges[i].children,
                None => &mut self.root,
            };
            let Some(&idx) = children.get(&ids[depth]) else {
                children.insert(ids[depth], next);
                self.edges.push(Edge {
                    label: ids[depth..].to_vec(),
                    checkpoints: vec![(ids.len(), state)],
                    children: Children::default(),
                });
                return;
            };
            let edge = &mut self.edges[idx];
            let matched = common(&edge.label, &ids[depth..]);
            depth += matched;
            if depth == ids.len() {
                match edge.checkpoints.binary_search_by_key(&depth, |p| p.0) {
                    Ok(i) => edge.checkpoints[i].1 = state,
                    Err(i) => edge.checkpoints.insert(i, (depth, state)),
                }
                return;
            }
            if matched < edge.label.len() {
                // Keep checkpoints at the divergence point on the common edge.
                let cut = edge.checkpoints.partition_point(|p| p.0 <= depth);
                let old = Edge {
                    label: edge.label.split_off(matched),
                    checkpoints: edge.checkpoints.split_off(cut),
                    children: std::mem::take(&mut edge.children),
                };
                let old_idx = self.edges.len();
                self.edges[idx].children.insert(old.label[0], old_idx);
                self.edges.push(old);
            } else if edge.children.is_empty() {
                edge.label.extend_from_slice(&ids[depth..]);
                edge.checkpoints.push((ids.len(), state));
                return;
            }
            parent = Some(idx);
        }
    }

    pub fn get(&self, orders: &[OrderId]) -> Option<(usize, Arc<T>)> {
        let mut depth = 0;
        let mut children = &self.root;
        let mut best = None;
        while let Some(id) = orders.get(depth) {
            let Some(&idx) = children.get(id) else {
                break;
            };
            let edge = &self.edges[idx];
            let matched = common(&edge.label, &orders[depth..]);
            depth += matched;
            let count = edge.checkpoints.partition_point(|p| p.0 <= depth);
            if count > 0 {
                best = Some(&edge.checkpoints[count - 1]);
            }
            if matched < edge.label.len() {
                break;
            }
            children = &edge.children;
        }
        best.cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::B256;

    #[test]
    fn nested_splits_replacements_and_fallback_match_longest_prefix() {
        let mut index = Index::new();
        let mut reference = std::collections::HashMap::new();
        // Exhaust every binary path up to depth seven, mixing bundle and tx
        // orders. Interleave insertions at ancestors, siblings and descendants.
        let path = |n: u32| {
            (0..n.ilog2())
                .rev()
                .map(|bit| {
                    if n & (1 << bit) == 0 {
                        OrderId::Tx(B256::ZERO)
                    } else {
                        OrderId::Bundle(uuid::Uuid::nil())
                    }
                })
                .collect::<Vec<_>>()
        };
        let queries: Vec<_> = (1..256).map(path).collect();
        for i in 0..300 {
            let key = path(2 + (i * 101 + 239) % 254);
            index.insert(&key, Arc::new(i));
            reference.insert(key, i);
            for q in &queries {
                let expected = (1..=q.len())
                    .rev()
                    .find_map(|len| reference.get(&q[..len]).map(|&value| (len, value)));
                assert_eq!(index.get(q).map(|(len, v)| (len, *v)), expected);
            }
        }
    }
}
