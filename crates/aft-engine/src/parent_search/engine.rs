use super::{Child, ParentEmbedding, ParentSession};
use crate::context::AppContext;

/// One child's search engine context and what is installed in it.
#[doc(hidden)]
pub struct ChildEngine {
    pub ctx: AppContext,
}

impl ChildEngine {
    #[doc(hidden)]
    pub fn new(session: &ParentSession, child: &Child, embedding: &ParentEmbedding) -> Self {
        let mut config = crate::config::Config::default();
        config.project_root = Some(child.root.clone());
        // The engine reads the indexes installed below, never a view of its own.
        config.indexes.trigram = session.planes.trigram;
        config.indexes.semantic = session.planes.semantic;
        config.indexes.callgraph = false;
        config.semantic = embedding.config.clone();
        Self {
            ctx: AppContext::new(Box::new(crate::parser::TreeSitterProvider::new()), config),
        }
    }
}
