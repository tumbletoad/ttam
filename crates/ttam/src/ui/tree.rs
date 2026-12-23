//! The session tree in display order. Every link is an index in the
//! snapshot. Filtering and walking a tree both visit each link at most once.

use super::view::{Shown, matches_filter};
use std::collections::{HashMap, HashSet};
use ttam_core::model::Agent;

/// Parentage for counting, process ownership and inherited surfaces. A
/// parent in a different home still counts here but lives in another tree.
pub(super) fn parents(agents: &[Agent]) -> Vec<Option<usize>> {
    let by_id: HashMap<_, _> = agents
        .iter()
        .enumerate()
        .map(|(i, a)| (a.id.as_str(), i))
        .collect();
    agents
        .iter()
        .enumerate()
        .map(|(i, a)| {
            a.parent_id
                .as_deref()
                .and_then(|id| by_id.get(id).copied())
                .filter(|&p| p != i)
        })
        .collect()
}

/// The agents for which `is` holds and all those above them.
pub(super) fn with_ancestors(parents: &[Option<usize>], is: impl Fn(usize) -> bool) -> Vec<bool> {
    let mut marked = vec![false; parents.len()];
    for index in (0..parents.len()).filter(|&i| is(i)) {
        let mut next = Some(index);
        // Above a marked one all are marked, which also ends a cycle.
        while let Some(i) = next.filter(|&i| !marked[i]) {
            marked[i] = true;
            next = parents[i];
        }
    }
    marked
}

/// The parent under which each agent's row stands, which is in its own home.
pub(super) fn parents_in_home(agents: &[Agent], parents: &[Option<usize>]) -> Vec<Option<usize>> {
    let same = |(agent, parent): (&Agent, &Option<usize>)| {
        parent.filter(|&p| agents[p].home_id == agent.home_id)
    };
    agents.iter().zip(parents).map(same).collect()
}

/// The agent at the top above each one.
pub(super) fn roots(parents: &[Option<usize>]) -> Vec<usize> {
    let mut roots: Vec<Option<usize>> = vec![None; parents.len()];
    let mut path = Vec::new();
    for index in 0..parents.len() {
        let mut at = index;
        let root = loop {
            if let Some(root) = roots[at] {
                break root;
            }
            // Its own until its top is known, which ends a cycle.
            roots[at] = Some(at);
            path.push(at);
            match parents[at] {
                Some(parent) => at = parent,
                None => break at,
            }
        };
        for index in path.drain(..) {
            roots[index] = Some(root);
        }
    }
    roots.into_iter().flatten().collect()
}

struct Node {
    parent: Option<usize>,
    children: Vec<usize>,
    /// Visible and still to be placed. Clearing this as we walk breaks cycles.
    pending: bool,
}

pub(super) struct Tree {
    nodes: Vec<Node>,
    pub(super) parents_only: HashSet<usize>,
}

impl Tree {
    pub(super) fn new(
        agents: &[Agent],
        parents: &[Option<usize>],
        shown: &[Shown],
        query: &str,
    ) -> Self {
        let mut nodes: Vec<_> = agents
            .iter()
            .enumerate()
            .zip(parents_in_home(agents, parents))
            .map(|((i, a), parent)| Node {
                parent,
                children: Vec::new(),
                pending: query.is_empty() || matches_filter(a, shown[i], query),
            })
            .collect();
        let mut parents_only = HashSet::new();
        if !query.is_empty() {
            // Mark all direct matches first. A matching parent is selectable.
            for i in 0..nodes.len() {
                if !nodes[i].pending {
                    continue;
                }
                let mut next = nodes[i].parent;
                while let Some(p) = next {
                    if nodes[p].pending {
                        break;
                    }
                    nodes[p].pending = true;
                    parents_only.insert(p);
                    next = nodes[p].parent;
                }
            }
        }
        Self {
            nodes,
            parents_only,
        }
    }

    /// Take one home's rows. Roots and siblings follow the supplied order.
    pub(super) fn group(&mut self, members: &[usize]) -> Vec<AgentRow> {
        let mut rows = Vec::new();
        let mut stack = Vec::new();
        for &i in members {
            if self.nodes[i].pending
                && let Some(p) = self.nodes[i].parent
            {
                self.nodes[p].children.push(i);
            }
        }
        // The second pass starts any remaining cycle at its first member.
        for roots_only in [true, false] {
            for &i in members {
                if !self.nodes[i].pending || (roots_only && self.nodes[i].parent.is_some()) {
                    continue;
                }
                stack.push(AgentRow::root(i));
                while let Some(row) = stack.pop() {
                    self.nodes[row.index].pending = false;
                    let children = self.nodes[row.index]
                        .children
                        .iter()
                        .rev()
                        .filter(|&&k| self.nodes[k].pending);
                    for (n, &child) in children.enumerate() {
                        stack.push(row.child(child, n != 0));
                    }
                    rows.push(row);
                }
            }
        }
        rows
    }
}

// Past six levels the table shows an ellipsis and the last two levels.
// Store the visible branch marks, even for an arbitrarily deep chain.
const LEVELS: usize = 6;

#[derive(Clone, Debug)]
pub(super) struct AgentRow {
    pub(super) index: usize,
    pub(super) depth: usize,
    /// Right aligned, including this row. True if another sibling follows.
    more: [bool; LEVELS],
}

impl AgentRow {
    fn root(index: usize) -> Self {
        Self {
            index,
            depth: 0,
            more: [false; LEVELS],
        }
    }

    fn child(&self, index: usize, has_next: bool) -> Self {
        let mut more = self.more;
        more.rotate_left(1);
        more[LEVELS - 1] = has_next;
        Self {
            index,
            depth: self.depth + 1,
            more,
        }
    }
}

pub(super) fn tree_prefix(row: &AgentRow) -> String {
    if row.depth == 0 {
        return String::new();
    }
    let mut prefix = String::new();
    let levels = if row.depth > LEVELS {
        prefix.push('…');
        2
    } else {
        row.depth
    };
    for &continues in &row.more[LEVELS - levels..LEVELS - 1] {
        prefix.push_str(if continues { "│  " } else { "   " });
    }
    prefix.push_str(if row.more[LEVELS - 1] {
        "├─ "
    } else {
        "└─ "
    });
    prefix
}

#[cfg(test)]
mod tests {
    use super::roots;

    #[test]
    fn each_agent_has_one_root_and_a_cycle_ends() {
        let parents = [
            None,
            Some(0),
            Some(1),
            Some(4),
            Some(3),
            Some(4),
            None,
            Some(7),
        ];
        assert_eq!(roots(&parents), [0, 0, 0, 3, 3, 3, 6, 7]);
    }
}
