use super::*;

#[derive(Debug, Clone)]
pub enum ArtifactSource {
    Registered {
        /// Shared by the streams of one buffer.
        paths: std::sync::Arc<TaskPaths>,
        artifact: TaskArtifact,
    },
    #[cfg(test)]
    Exact(PathBuf),
}

#[derive(Debug, Clone)]
pub enum BgBuffer {
    Pipes {
        stdout: ArtifactSource,
        stderr: ArtifactSource,
    },
    Pty {
        combined: ArtifactSource,
    },
}
