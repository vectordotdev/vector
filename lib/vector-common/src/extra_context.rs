//! `ExtraContext` is used for passing extra data to Vector's components when Vector is used as a library.
use std::{
    any::{Any, TypeId},
    collections::HashMap,
    marker::{Send, Sync},
    sync::Arc,
};

/// Structure containing any extra data.
/// The data is held in an [`Arc`] so is cheap to clone.
#[derive(Clone, Debug, Default)]
pub struct ExtraContext(Arc<HashMap<TypeId, ContextItem>>);

type ContextItem = Arc<dyn Any + Send + Sync>;

impl ExtraContext {
    /// Create a new `ExtraContext` that contains the single passed in value.
    pub fn single_value<T: Any + Send + Sync>(value: T) -> Self {
        [Arc::new(value) as _].into_iter().collect()
    }

    /// Return a copy of this context with `value` inserted or replaced by its type.
    #[must_use]
    pub fn with<T: Any + Send + Sync>(&self, value: T) -> Self {
        let mut items = self.0.as_ref().clone();
        items.insert(TypeId::of::<T>(), Arc::new(value));
        Self(Arc::new(items))
    }

    #[cfg(test)]
    /// This is only available for tests due to panic implications of making an Arc
    /// mutable when there may be multiple references to it.
    fn insert<T: Any + Send + Sync>(&mut self, value: T) {
        Arc::get_mut(&mut self.0)
            .expect("only insert into extra context when there is a single reference to it")
            .insert(value.type_id(), Arc::new(value));
    }

    /// Get an object from the context.
    #[must_use]
    pub fn get<T: 'static>(&self) -> Option<&T> {
        self.0
            .get(&TypeId::of::<T>())
            .and_then(|t| t.downcast_ref())
    }

    /// Get an object from the context, if it doesn't exist return the default.
    #[must_use]
    pub fn get_or_default<T: Clone + Default + 'static>(&self) -> T {
        self.get().cloned().unwrap_or_default()
    }
}

impl FromIterator<ContextItem> for ExtraContext {
    fn from_iter<T: IntoIterator<Item = ContextItem>>(iter: T) -> Self {
        Self(Arc::new(
            iter.into_iter()
                .map(|item| (item.as_ref().type_id(), item))
                .collect(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Eq, PartialEq, Debug, Default)]
    struct Peas {
        beans: usize,
    }

    #[derive(Clone, Eq, PartialEq, Debug, Default)]
    struct Potatoes(usize);

    #[test]
    fn get_fetches_item() {
        let peas = Peas { beans: 42 };
        let potatoes = Potatoes(8);

        let mut context = ExtraContext::default();
        context.insert(peas);
        context.insert(potatoes);

        assert_eq!(&Peas { beans: 42 }, context.get::<Peas>().unwrap());
        assert_eq!(&Potatoes(8), context.get::<Potatoes>().unwrap());
    }

    #[test]
    fn get_or_default_fetches_item() {
        let potatoes = Potatoes(8);

        let mut context = ExtraContext::default();
        context.insert(potatoes);

        assert_eq!(Potatoes(8), context.get_or_default::<Potatoes>());
        assert_eq!(Peas::default(), context.get_or_default::<Peas>());
    }

    #[test]
    fn with_preserves_existing_values_and_adds_a_value() {
        let context = ExtraContext::single_value(Peas { beans: 42 }).with(Potatoes(8));

        assert_eq!(context.get::<Peas>(), Some(&Peas { beans: 42 }));
        assert_eq!(context.get::<Potatoes>(), Some(&Potatoes(8)));
    }

    #[test]
    fn duplicate_types() {
        let potatoes = Potatoes(8);
        let potatoes99 = Potatoes(99);

        let mut context = ExtraContext::default();
        context.insert(potatoes);
        context.insert(potatoes99);

        assert_eq!(&Potatoes(99), context.get::<Potatoes>().unwrap());
    }
}
