mod admission {
    use super::super::*;
    pub(super) use aft_subc::testing::shells_bash::shells::admission::*;
    mod tests;
}
use aft_subc::testing::shells_bash::shells::{capture, wire};
mod output {
    use super::wire::*;
    use aft_subc::testing::shells_bash::shells::output::*;
    mod tests;
}
mod runtime;
mod samples;
mod state {
    use super::wire::*;
    pub(super) use aft_subc::testing::shells_bash::shells::state::*;
    mod tests;
}
