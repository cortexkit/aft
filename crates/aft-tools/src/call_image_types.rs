//! The asking model's picture types for a single tool-provider call.

use std::cell::Cell;
use std::marker::PhantomData;
use std::rc::Rc;

use cortexkit_role_tool_provider::call;
use serde_json::Value;

#[derive(Clone, Copy)]
pub struct ImageTypes {
    takes_pictures: bool,
    jpeg: bool,
    gif: bool,
    webp: bool,
}

impl ImageTypes {
    pub fn from_call(body: &Value) -> Option<Self> {
        let types = call::image_types(body)?;
        Some(Self {
            takes_pictures: !types.is_empty(),
            jpeg: types.contains(&"image/jpeg"),
            gif: types.contains(&"image/gif"),
            webp: call::may_choose_image_type(body, "image/webp"),
        })
    }

    pub(crate) fn takes_pictures(self) -> bool {
        self.takes_pictures
    }

    pub(crate) fn accepts(self, mime: &str) -> bool {
        self.takes_pictures
            && match mime {
                // PNG is the contract's fallback when no other format fits.
                "image/png" => true,
                "image/jpeg" => self.jpeg,
                "image/gif" => self.gif,
                "image/webp" => self.webp,
                _ => false,
            }
    }
}

thread_local! {
    static CURRENT: Cell<Option<ImageTypes>> = const { Cell::new(None) };
}

pub(crate) fn current() -> Option<ImageTypes> {
    CURRENT.get()
}

/// Scoped to the command executor thread, not to the connected session.
#[must_use]
pub struct Guard(Option<ImageTypes>, PhantomData<Rc<()>>);

pub fn enter(types: Option<ImageTypes>) -> Guard {
    Guard(CURRENT.replace(types), PhantomData)
}

impl Drop for Guard {
    fn drop(&mut self) {
        CURRENT.set(self.0);
    }
}
