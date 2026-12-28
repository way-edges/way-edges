use std::{cell::RefCell, collections::HashSet, rc::Rc, time::Duration};

use config::def::shared::Curve;

use super::{ToggleAnimation, ToggleAnimationRc, ToggleDirection};

// use way_edges_derive::wrap_rc;

// #[wrap_rc(rc = "pub", normal = "pub")]
#[derive(Debug, Clone)]
pub struct AnimationList {
    inner: Rc<RefCell<HashSet<ToggleAnimationRc>>>,
    children: Rc<RefCell<Vec<AnimationList>>>,
}
impl AnimationList {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(RefCell::new(HashSet::new())),
            children: Rc::new(RefCell::new(Vec::new())),
        }
    }

    // this is mainly for
    pub fn has_in_progress(&self) -> bool {
        self.inner
            .borrow()
            .iter()
            .any(|f| f.borrow().is_in_progress())
            || self.children.borrow().iter().any(|c| c.has_in_progress())
    }

    pub fn new_transition(&mut self, time_cost: u64, curve: Curve) -> ToggleAnimationRc {
        let item = ToggleAnimationRc::new(ToggleAnimation::new(
            Duration::from_millis(time_cost),
            curve,
        ));
        self.inner.borrow_mut().insert(item.clone());
        item
    }

    pub fn new_transition_finished(
        &mut self,
        time_cost: u64,
        curve: Curve,
        direction: ToggleDirection,
    ) -> ToggleAnimationRc {
        let item = ToggleAnimationRc::new(ToggleAnimation::new(
            Duration::from_millis(time_cost),
            curve,
        ));
        item.borrow_mut().finish_at(direction);
        self.inner.borrow_mut().insert(item.clone());
        item
    }

    pub fn refresh(&mut self) {
        self.inner
            .borrow()
            .iter()
            .for_each(|f| f.borrow_mut().refresh());
        self.children
            .borrow_mut()
            .iter_mut()
            .for_each(|c| c.refresh());
    }

    pub fn extend_list(&mut self, l: &Self) {
        if Rc::ptr_eq(&self.inner, &l.inner) {
            return;
        }
        let mut children = self.children.borrow_mut();
        if !children.iter().any(|c| Rc::ptr_eq(&c.inner, &l.inner)) {
            children.push(l.clone());
        }
    }

    pub fn add_item(&mut self, item: ToggleAnimationRc) {
        self.inner.borrow_mut().insert(item);
    }

    pub fn remove_item(&mut self, item: &ToggleAnimationRc) {
        self.inner.borrow_mut().remove(item);
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.inner.borrow().len()
            + self
                .children
                .borrow()
                .iter()
                .map(|c| c.len())
                .sum::<usize>()
    }
}

impl Default for AnimationList {
    fn default() -> Self {
        Self::new()
    }
}
