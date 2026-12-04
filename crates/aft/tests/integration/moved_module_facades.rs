//! Compile-only coverage for public module paths that survive a change of owner.

#![allow(
    unused_imports,
    reason = "the module only checks that these paths resolve"
)]

use aft::{
    compress as _, engram_catalog as _, fleet_status as _, list_surfaces as _, ort_pin as _,
    query_shape as _, secret as _, secret_proxy as _, url_fetch as _, worker_jail_canary as _,
};
use aft_engine::{
    compress as _, engram_catalog as _, fleet_status as _, list_surfaces as _, ort_pin as _,
    query_shape as _, secret as _, secret_proxy as _, url_fetch as _, worker_jail_canary as _,
};
