//! Bounded, on-device model reading of blocks in an already opened scan.

mod join;
mod math;
mod numbers;
mod pixels;
mod table;

use serde::{Deserialize, Serialize};
use std::time::Instant;

pub use join::{join, looks_like_table, Joined, Reading};
pub use pixels::{GrayPage, Png};

/// A rectangle in upright raster coordinates, with exclusive right and bottom.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Rect(pub [u32; 4]);

impl Rect {
    pub fn fits(self, width: u32, height: u32) -> bool {
        let [left, top, right, bottom] = self.0;
        left < right && top < bottom && right <= width && bottom <= height
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Table,
    Text,
    Other,
}

#[derive(Clone, Copy, Debug)]
pub struct Block {
    pub kind: Kind,
    pub rect: Rect,
    pub order: usize,
    pub score: f32,
}

/// The layout reader receives the exact PNG whose coordinates it returns.
pub trait Layout {
    type Error;

    fn blocks(&mut self, image: &Png, deadline: Instant) -> Result<Vec<Block>, Self::Error>;
}

pub const BLOCKS_VERSION: u32 = 2;
const MAX_BLOCKS: usize = 20;

pub fn select_blocks(
    mut blocks: Vec<Block>,
    size: (u32, u32),
    unknown_letters: bool,
) -> Vec<Block> {
    blocks.retain(|block| {
        block.rect.fits(size.0, size.1)
            && (0.0..=1.0).contains(&block.score)
            && (block.kind == Kind::Table || (unknown_letters && block.kind == Kind::Text))
    });
    blocks.sort_by_key(|block| block.order);
    blocks.truncate(MAX_BLOCKS);
    blocks
}

pub struct SimplePage {
    pub turns: u8,
    pub unknown_letters: bool,
    /// Ordered simple-reader lines with unit-square, top-left rectangles.
    pub lines: Vec<(String, [f32; 4])>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct SavedPage {
    pub fingerprint: String,
    pub blocks_version: u32,
    pub rendered: Option<String>,
    /// Every block that the layout found was read by the model.
    #[serde(default)]
    pub whole: bool,
    pub blocks: Vec<Rect>,
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct ModelLayer(pub(crate) std::collections::BTreeMap<u32, SavedPage>);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_model_blocks_keep_reading_order_and_bound_the_work() {
        let mut blocks: Vec<_> = (0..24)
            .rev()
            .map(|order| Block {
                kind: Kind::Table,
                rect: Rect([1, 1, 9, 9]),
                order,
                score: 0.9,
            })
            .collect();
        blocks.push(Block {
            kind: Kind::Text,
            rect: Rect([0, 0, 4, 4]),
            order: 0,
            score: 0.99,
        });
        blocks.push(Block {
            kind: Kind::Table,
            rect: Rect([3, 3, 15, 15]),
            order: 0,
            score: 0.9,
        });
        let tables = select_blocks(blocks.clone(), (10, 10), false);
        assert_eq!(
            tables.iter().map(|b| b.order).collect::<Vec<_>>(),
            (0..20).collect::<Vec<_>>()
        );
        assert!(tables
            .iter()
            .all(|b| b.kind == Kind::Table && b.rect.fits(10, 10)));
        let with_unknown_letters = select_blocks(blocks, (10, 10), true);
        assert!(with_unknown_letters.iter().any(|b| b.kind == Kind::Text));
        assert_eq!(with_unknown_letters.len(), 20);
    }
}
