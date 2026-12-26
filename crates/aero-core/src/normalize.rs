//! 3-subpass $O(N)$ tree normalization and opposite-orientation cascade (TDD.md §3.2).

use smallvec::SmallVec;

use crate::world::{
    ContainerKey, ContainerLifeStatus, ContainerParent, LayoutKind, Orientation, TilingChild,
    WindowPlacement, WorkspaceKey, WorldState, sanitize_weight,
};

impl WorldState {
    /// Normalizes every workspace in `WorldState`.
    pub fn normalize_all_workspaces(&mut self) {
        let ws_keys: Vec<WorkspaceKey> = self.workspaces.keys().collect();
        for ws in ws_keys {
            self.normalize_workspace(ws);
        }
    }

    /// Runs the 3-subpass tree normalization + Pass 2 orientation cascade on `ws` (TDD.md §3.2).
    pub fn normalize_workspace(&mut self, ws: WorkspaceKey) {
        let Some(root) = self.workspaces.get(ws).map(|w| w.root_tiling) else {
            return;
        };

        // Subpass 1a: Bottom-up empty non-root container pruning.
        self.prune_empty_subcontainers(root, true);

        // Subpass 1b: Pre-order root absorption while `flatten_containers && root == [Container]`.
        if self.settings.flatten_containers {
            self.absorb_single_child_into_root(root);
        }

        // Subpass 1c: Post-order non-root single-child flattening & tombstone status recomputation.
        self.flatten_and_mark_status(root, true);
        if let Some(r) = self.containers.get_mut(root) {
            r.life_status = ContainerLifeStatus::Alive;
        }

        // Pass 2: Top-down opposite-orientation cascade.
        if self.settings.opposite_orientation
            && let Some(root_orient) = self.containers.get(root).map(|c| c.orientation)
        {
            self.cascade_opposite_orientations(root, root_orient, true);
        }

        if let Some(w) = self.workspaces.get_mut(ws) {
            w.layout_dirty = true;
        }
    }

    /// Subpass 1a: Post-order remove empty non-root containers.
    fn prune_empty_subcontainers(&mut self, container: ContainerKey, is_root: bool) -> bool {
        let child_containers: SmallVec<[ContainerKey; 8]> = self
            .containers
            .get(container)
            .map(|c| {
                c.children
                    .iter()
                    .filter_map(|&ch| match ch {
                        TilingChild::Container(sub) => Some(sub),
                        TilingChild::Window(_) => None,
                    })
                    .collect()
            })
            .unwrap_or_default();

        for sub in child_containers {
            if self.prune_empty_subcontainers(sub, false) {
                if let Some(p) = self.containers.get_mut(container) {
                    let target = TilingChild::Container(sub);
                    p.children.retain(|ch| *ch != target);
                    p.mru_order.retain(|ch| *ch != target);
                }
                self.containers.remove(sub);
            }
        }

        !is_root
            && self
                .containers
                .get(container)
                .is_some_and(|c| c.children.is_empty())
    }

    /// Subpass 1b: Pre-order root absorption preserving sole child's orientation & layout.
    fn absorb_single_child_into_root(&mut self, root: ContainerKey) {
        loop {
            let sole_container = self.containers.get(root).and_then(|r| {
                if r.children.len() == 1 {
                    match r.children[0] {
                        TilingChild::Container(sub) => Some(sub),
                        TilingChild::Window(_) => None,
                    }
                } else {
                    None
                }
            });
            let Some(sub_ck) = sole_container else {
                break;
            };
            let Some(sub_node) = self.containers.remove(sub_ck) else {
                break;
            };

            let absorbed_children = sub_node.children.clone();
            if let Some(root_node) = self.containers.get_mut(root) {
                root_node.orientation = sub_node.orientation;
                root_node.layout = sub_node.layout;
                root_node.children = sub_node.children;
                root_node.mru_order = sub_node.mru_order;
            }
            for child in absorbed_children {
                match child {
                    TilingChild::Window(wk) => {
                        if let Some(win) = self.windows.get_mut(wk) {
                            win.placement = WindowPlacement::Tiling { parent: root };
                        }
                    }
                    TilingChild::Container(grandchild_ck) => {
                        if let Some(gc) = self.containers.get_mut(grandchild_ck) {
                            gc.parent = ContainerParent::Container(root);
                        }
                    }
                }
            }
        }
    }

    /// Subpass 1c: Post-order flatten single-child non-root containers (preserving MRU rank &
    /// transferring weight) and compute exact `ContainerLifeStatus` bottom-up.
    fn flatten_and_mark_status(&mut self, container: ContainerKey, is_root: bool) {
        let child_containers: SmallVec<[ContainerKey; 8]> = self
            .containers
            .get(container)
            .map(|c| {
                c.children
                    .iter()
                    .filter_map(|&ch| match ch {
                        TilingChild::Container(sub) => Some(sub),
                        TilingChild::Window(_) => None,
                    })
                    .collect()
            })
            .unwrap_or_default();

        for sub in child_containers {
            self.flatten_and_mark_status(sub, false);

            let should_flatten = self.settings.flatten_containers
                && self
                    .containers
                    .get(sub)
                    .is_some_and(|c| c.children.len() == 1);

            if should_flatten
                && let Some(sub_node) = self.containers.remove(sub)
                && let Some(&sole_child) = sub_node.children.first()
            {
                let sub_weight = sanitize_weight(sub_node.weight);
                let sub_token = TilingChild::Container(sub);
                if let Some(parent_node) = self.containers.get_mut(container) {
                    if let Some(slot) = parent_node.children.iter_mut().find(|ch| **ch == sub_token)
                    {
                        *slot = sole_child;
                    }
                    if let Some(mru_slot) = parent_node
                        .mru_order
                        .iter_mut()
                        .find(|ch| **ch == sub_token)
                    {
                        *mru_slot = sole_child;
                    }
                }
                self.set_tiling_child_weight(sole_child, sub_weight);
                match sole_child {
                    TilingChild::Window(wk) => {
                        if let Some(win) = self.windows.get_mut(wk) {
                            win.placement = WindowPlacement::Tiling { parent: container };
                        }
                    }
                    TilingChild::Container(grandchild_ck) => {
                        if let Some(gc) = self.containers.get_mut(grandchild_ck) {
                            gc.parent = ContainerParent::Container(container);
                        }
                    }
                }
            }
        }

        if is_root {
            if let Some(r) = self.containers.get_mut(container) {
                r.life_status = ContainerLifeStatus::Alive;
            }
            return;
        }

        let inhabited_cnt = self.containers.get(container).map_or(0, |c| {
            c.children
                .iter()
                .filter(|&&ch| self.is_child_structurally_inhabited(ch))
                .count()
        });
        let status = match inhabited_cnt {
            0 => ContainerLifeStatus::DeadOrInvisible,
            1 if self.settings.flatten_containers => ContainerLifeStatus::MustBeFlattened,
            _ => ContainerLifeStatus::Alive,
        };
        if let Some(c) = self.containers.get_mut(container) {
            c.life_status = status;
        }
    }

    /// Pass 2: Top-down opposite-orientation cascade respecting `MustBeFlattened` transparency.
    fn cascade_opposite_orientations(
        &mut self,
        container: ContainerKey,
        parent_effective_orient: Orientation,
        is_root: bool,
    ) {
        let Some(status) = self.containers.get(container).map(|c| c.life_status) else {
            return;
        };

        let effective_orient = if is_root {
            parent_effective_orient
        } else {
            match status {
                ContainerLifeStatus::DeadOrInvisible => return,
                ContainerLifeStatus::MustBeFlattened => {
                    if let Some(c) = self.containers.get_mut(container) {
                        c.orientation = parent_effective_orient;
                    }
                    parent_effective_orient
                }
                ContainerLifeStatus::Alive => {
                    if let Some(c) = self.containers.get(container)
                        && c.layout == LayoutKind::Accordion
                    {
                        c.orientation
                    } else {
                        let flipped = parent_effective_orient.opposite();
                        if let Some(c) = self.containers.get_mut(container) {
                            c.orientation = flipped;
                        }
                        flipped
                    }
                }
            }
        };

        let child_containers: SmallVec<[ContainerKey; 8]> = self
            .containers
            .get(container)
            .map(|c| {
                c.children
                    .iter()
                    .filter_map(|&ch| match ch {
                        TilingChild::Container(sub) => Some(sub),
                        TilingChild::Window(_) => None,
                    })
                    .collect()
            })
            .unwrap_or_default();

        for sub in child_containers {
            self.cascade_opposite_orientations(sub, effective_orient, false);
        }
    }

    /// Sets `container`'s orientation to `target`, flipping the ancestor chain up to root when
    /// `opposite_orientation == true` so Pass 2 preserves `target` cleanly (TDD.md §3.2 #4).
    pub fn change_container_orientation(&mut self, container: ContainerKey, target: Orientation) {
        let Some(effective) = self.resolve_alive_container(container) else {
            return;
        };
        if !self.settings.opposite_orientation {
            if let Some(c) = self.containers.get_mut(effective) {
                c.orientation = target;
            }
            if let Some(ws) = self.container_workspace(effective)
                && let Some(w) = self.workspaces.get_mut(ws)
            {
                w.layout_dirty = true;
            }
            return;
        }

        // Walk up to root alternating target orientation across every `Alive` (and root) ancestor.
        let mut cursor = effective;
        let mut desired = target;
        let mut guard = 0usize;
        while guard <= self.containers.len() {
            guard += 1;
            let Some(parent) = self.containers.get(cursor).map(|c| c.parent) else {
                break;
            };
            let is_root = matches!(parent, ContainerParent::Workspace(_));
            let is_alive = is_root
                || self
                    .containers
                    .get(cursor)
                    .is_some_and(|c| c.life_status == ContainerLifeStatus::Alive);
            let is_nested_accordion = !is_root
                && is_alive
                && self
                    .containers
                    .get(cursor)
                    .is_some_and(|c| c.layout == LayoutKind::Accordion);
            if is_alive {
                if let Some(c) = self.containers.get_mut(cursor) {
                    c.orientation = desired;
                }
                if is_nested_accordion {
                    if let Some(ws) = self.container_workspace(cursor) {
                        self.normalize_workspace(ws);
                    }
                    break;
                }
                desired = desired.opposite();
            }
            match parent {
                ContainerParent::Container(p) => cursor = p,
                ContainerParent::Workspace(ws) => {
                    self.normalize_workspace(ws);
                    break;
                }
            }
        }
    }
}
