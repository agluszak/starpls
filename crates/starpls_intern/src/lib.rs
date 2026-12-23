//! Taken from https://github.com/rust-lang/rust-analyzer/blob/efc87092b3d9e350f12b87f5e3823bc44561ba9b/crates/intern/src/lib.rs
//! Global `Arc`-based object interning infrastructure.
//!
//! Eventually this should probably be replaced with salsa-based interning.

use std::fmt::Debug;
use std::fmt::Display;
use std::fmt::{self};
use std::hash::BuildHasherDefault;
use std::hash::Hash;
use std::hash::Hasher;
use std::ops::Deref;
use std::sync::OnceLock;

use dashmap::DashMap;
use rustc_hash::FxHasher;
use triomphe::Arc;

type InternMap<T> = DashMap<Arc<T>, (), BuildHasherDefault<FxHasher>>;

pub struct Interned<T: Internable + ?Sized> {
    arc: Arc<T>,
}

impl<T: Internable> Interned<T> {
    pub fn new(obj: T) -> Self {
        let map = T::storage().get();
        if let Some(entry) = map.get(&obj) {
            return Self {
                arc: entry.key().clone(),
            };
        }
        Self::insert(Arc::new(obj))
    }
}

impl Interned<str> {
    pub fn new_str(s: &str) -> Self {
        let map = str::storage().get();
        if let Some(entry) = map.get(s) {
            return Self {
                arc: entry.key().clone(),
            };
        }
        Self::insert(Arc::from(s))
    }
}

impl<T: Internable + ?Sized> Interned<T> {
    fn insert(arc: Arc<T>) -> Self {
        // Another thread may have inserted an equal key since the lookup.
        let entry = T::storage().get().entry(arc).or_insert(());
        Self {
            arc: entry.key().clone(),
        }
    }
}

impl<T: Internable + ?Sized> Drop for Interned<T> {
    fn drop(&mut self) {
        // Recheck under the shard lock in case a reader acquired another reference.
        if Arc::count(&self.arc) == 2 {
            T::storage()
                .get()
                .remove_if(&self.arc, |key, _| Arc::count(key) == 2);
        }
    }
}

/// Compares interned `Ref`s using pointer equality.
impl<T: Internable> PartialEq for Interned<T> {
    // NOTE: No `?Sized` because `ptr_eq` doesn't work right with trait objects.

    #[inline]
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.arc, &other.arc)
    }
}

impl<T: Internable> Eq for Interned<T> {}

impl PartialEq for Interned<str> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.arc, &other.arc)
    }
}

impl Eq for Interned<str> {}

impl<T: Internable + ?Sized> Hash for Interned<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // NOTE: Cast disposes vtable pointer / slice/str length.
        state.write_usize(Arc::as_ptr(&self.arc) as *const () as usize)
    }
}

impl<T: Internable + ?Sized> AsRef<T> for Interned<T> {
    #[inline]
    fn as_ref(&self) -> &T {
        &self.arc
    }
}

impl<T: Internable + ?Sized> Deref for Interned<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.arc
    }
}

impl<T: Internable + ?Sized> Clone for Interned<T> {
    fn clone(&self) -> Self {
        Self {
            arc: self.arc.clone(),
        }
    }
}

impl<T: Debug + Internable + ?Sized> Debug for Interned<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (*self.arc).fmt(f)
    }
}

impl<T: Display + Internable + ?Sized> Display for Interned<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (*self.arc).fmt(f)
    }
}

pub struct InternStorage<T: ?Sized> {
    map: OnceLock<InternMap<T>>,
}

impl<T: ?Sized> InternStorage<T> {
    pub const fn new() -> Self {
        Self {
            map: OnceLock::new(),
        }
    }
}

impl<T: Internable + ?Sized> InternStorage<T> {
    fn get(&self) -> &InternMap<T> {
        self.map.get_or_init(DashMap::default)
    }
}

pub trait Internable: Hash + Eq + 'static {
    fn storage() -> &'static InternStorage<Self>;
}

/// Implements `Internable` for a given list of types, making them usable with `Interned`.
#[macro_export]
#[doc(hidden)]
macro_rules! _impl_internable {
    ( $($t:path),+ $(,)? ) => { $(
        impl $crate::Internable for $t {
            fn storage() -> &'static $crate::InternStorage<Self> {
                static STORAGE: $crate::InternStorage<$t> = $crate::InternStorage::new();
                &STORAGE
            }
        }
    )+ };
}

pub use crate::_impl_internable as impl_internable;

impl_internable!(str,);

#[test]
fn identical_strings_share_storage() {
    let first = Interned::new_str("shared");
    let second = std::thread::spawn(|| Interned::new_str("shared"))
        .join()
        .unwrap();
    assert_eq!(first, second);
    drop(first);
    assert_eq!(second, Interned::new_str("shared"));
}
