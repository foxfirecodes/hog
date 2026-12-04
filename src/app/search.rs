use crate::scan::{Kind, Node, NodeId, Tree};

use super::{Branches, compare_nodes, contains_literal};

#[derive(Clone, Copy)]
pub(super) enum Direction {
    Next,
    Previous,
}

#[derive(Default)]
pub(super) struct Search {
    pub input: Option<String>,
    pub pattern: Option<String>,
    pub job: Option<Jump>,
    pub no_match: bool,
}

impl Search {
    pub fn edit(&mut self) {
        self.input = Some(String::new());
    }

    pub fn submit(&mut self) {
        let text = self.input.take().unwrap();
        if !text.is_empty() {
            self.pattern = Some(text);
        }
        self.jump(Direction::Next);
    }

    pub fn jump(&mut self, direction: Direction) {
        if self.pattern.is_some() {
            self.job = Some(Jump::Waiting(direction));
            self.no_match = false;
        }
    }

    pub fn matches(&self, node: &Node) -> bool {
        let Some(pattern) = &self.pattern else {
            return false;
        };
        let name = node.name.as_encoded_bytes();
        if let Some(directory) = pattern.strip_suffix('/') {
            node.kind == Kind::Directory && name == directory.as_bytes()
        } else {
            contains_literal(name, pattern.as_bytes())
        }
    }
}

pub(super) enum Jump {
    Waiting(Direction),
    Walking(Walk),
}

impl Jump {
    pub fn direction(&self) -> Direction {
        match self {
            Self::Waiting(direction) => *direction,
            Self::Walking(walk) => walk.direction,
        }
    }
}

struct Siblings {
    ids: Vec<NodeId>,
    cursor: usize,
}

pub(super) struct Walk {
    root: NodeId,
    anchor: Option<NodeId>,
    direction: Direction,
    levels: Vec<Siblings>,
    wrapped: bool,
    finished: bool,
}

impl Walk {
    pub fn root(&self) -> NodeId {
        self.root
    }

    pub fn new(
        tree: &Tree,
        root: NodeId,
        anchor: Option<NodeId>,
        direction: Direction,
        apparent: bool,
        branches: &Branches<'_>,
    ) -> Self {
        let mut path = Vec::new();
        let mut node = anchor.unwrap_or(root);
        while node != root {
            path.push(node);
            node = tree.nodes[node].parent;
        }
        let mut levels = Vec::with_capacity(path.len());
        for child in path.into_iter().rev() {
            let ids = children(tree, tree.nodes[child].parent, apparent, branches);
            let cursor = ids
                .iter()
                .position(|&id| id == child)
                .expect("the selected path is in the view");
            levels.push(Siblings { ids, cursor });
        }
        Self {
            root,
            anchor,
            direction,
            levels,
            wrapped: false,
            finished: false,
        }
    }

    pub fn step(&mut self, tree: &Tree, apparent: bool, branches: &Branches<'_>) -> Option<NodeId> {
        if self.finished {
            return None;
        }
        let mut candidate = self.advance(tree, apparent, branches);
        if candidate.is_none() && self.anchor.is_some() && !self.wrapped {
            self.wrapped = true;
            candidate = self.advance(tree, apparent, branches);
        }
        self.finished = candidate.is_none() || (self.wrapped && candidate == self.anchor);
        candidate
    }

    fn current(&self) -> Option<NodeId> {
        self.levels.last().map(|level| level.ids[level.cursor])
    }

    fn advance(&mut self, tree: &Tree, apparent: bool, branches: &Branches<'_>) -> Option<NodeId> {
        match self.direction {
            Direction::Next => {
                let parent = self.current().unwrap_or(self.root);
                if let Some(node) = self.descend(tree, apparent, branches, parent, false) {
                    return Some(node);
                }
                while let Some(level) = self.levels.last_mut() {
                    if level.cursor + 1 < level.ids.len() {
                        level.cursor += 1;
                        return self.current();
                    }
                    self.levels.pop();
                }
                None
            }
            Direction::Previous => {
                let start = if let Some(level) = self.levels.last_mut() {
                    if level.cursor == 0 {
                        self.levels.pop();
                        return self.current();
                    }
                    level.cursor -= 1;
                    level.ids[level.cursor]
                } else {
                    self.root
                };
                let mut node = start;
                while let Some(child) = self.descend(tree, apparent, branches, node, true) {
                    node = child;
                }
                (node != self.root).then_some(node)
            }
        }
    }

    fn descend(
        &mut self,
        tree: &Tree,
        apparent: bool,
        branches: &Branches<'_>,
        parent: NodeId,
        last: bool,
    ) -> Option<NodeId> {
        let ids = children(tree, parent, apparent, branches);
        let cursor = if last { ids.len().saturating_sub(1) } else { 0 };
        let id = *ids.get(cursor)?;
        self.levels.push(Siblings { ids, cursor });
        Some(id)
    }
}

fn children(tree: &Tree, parent: NodeId, apparent: bool, branches: &Branches<'_>) -> Vec<NodeId> {
    let mut ids: Vec<_> = tree.nodes[parent]
        .children
        .iter()
        .copied()
        .filter(|&child| branches.includes(child))
        .collect();
    ids.sort_unstable_by(|&left, &right| compare_nodes(tree, left, right, apparent));
    ids
}
