use std::{
    any::TypeId,
    cell::RefCell,
    collections::{HashMap, HashSet},
};

use super::ComponentMarker;

/// Restricts which registered components are included when generating a schema.
///
/// Component kinds without an entry are not filtered.
#[derive(Clone, Debug, Default)]
pub struct ComponentSchemaFilter {
    allowed: HashMap<TypeId, HashSet<String>>,
}

impl ComponentSchemaFilter {
    /// Allows the given components of kind `T`, in addition to any already allowed.
    ///
    /// Calling this with no names still filters `T`, excluding all of its components.
    pub fn allow<T: ComponentMarker + 'static>(&mut self, names: impl IntoIterator<Item = String>) {
        self.allowed
            .entry(TypeId::of::<T>())
            .or_default()
            .extend(names);
    }
}

thread_local! {
    static ACTIVE_FILTER: RefCell<Option<ComponentSchemaFilter>> = const { RefCell::new(None) };
}

/// Installs a component filter on the current thread, restoring the previous one when dropped.
pub(crate) struct ComponentSchemaFiltering {
    previous: Option<ComponentSchemaFilter>,
}

impl ComponentSchemaFiltering {
    pub(crate) fn enable(filter: ComponentSchemaFilter) -> Self {
        let previous = ACTIVE_FILTER.replace(Some(filter));
        Self { previous }
    }
}

impl Drop for ComponentSchemaFiltering {
    fn drop(&mut self) {
        ACTIVE_FILTER.set(self.previous.take());
    }
}

/// Returns whether the active filter, if any, includes the component of kind `T` with the given name.
pub(crate) fn is_allowed<T: ComponentMarker + 'static>(component_name: &str) -> bool {
    ACTIVE_FILTER.with_borrow(|filter| {
        filter
            .as_ref()
            .and_then(|filter| filter.allowed.get(&TypeId::of::<T>()))
            .is_none_or(|names| names.contains(component_name))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::{SinkComponent, SourceComponent};

    #[test]
    fn filter_is_scoped_to_the_guard_and_the_current_thread() {
        assert!(is_allowed::<SourceComponent>("file"));

        let mut outer = ComponentSchemaFilter::default();
        outer.allow::<SourceComponent>(["file".to_owned()]);
        let outer = ComponentSchemaFiltering::enable(outer);
        assert!(is_allowed::<SourceComponent>("file"));
        assert!(!is_allowed::<SourceComponent>("http_server"));
        // Kinds the filter does not mention are not filtered.
        assert!(is_allowed::<SinkComponent>("http"));
        std::thread::spawn(|| assert!(is_allowed::<SourceComponent>("http_server")))
            .join()
            .unwrap();

        {
            let mut inner = ComponentSchemaFilter::default();
            inner.allow::<SinkComponent>([]);
            let _inner = ComponentSchemaFiltering::enable(inner);
            assert!(!is_allowed::<SinkComponent>("http"));
            assert!(is_allowed::<SourceComponent>("http_server"));
        }
        assert!(is_allowed::<SinkComponent>("http"));
        assert!(!is_allowed::<SourceComponent>("http_server"));

        drop(outer);
        assert!(is_allowed::<SourceComponent>("http_server"));
    }
}
