use super::*;
use crate::subc::test_support::{test_ctx, test_root};
use aft_base::protocol::Response;
use aft_engine::executor::Lane;
use aft_engine::test_bridge::search_misc::{
    InspectCacheTestExt as _, InspectManagerTestExt as _, WatcherRescanIntervalTestExt as _,
};

mod channel0_probe;

include!("tests/report_cases.rs");
include!("tests/rollup_cases.rs");
