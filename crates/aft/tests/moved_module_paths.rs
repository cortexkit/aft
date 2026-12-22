//! Compile-only guard for public imports. These imports deliberately use the
//! compatibility paths rather than the defining modules.
#![allow(unused_imports)]

use aft::bash_background::process::is_process_alive;
use aft::{
    compress, engram_catalog, list_surfaces, ort_pin, query_shape, secret, secret_proxy, url_fetch,
    worker_jail_canary,
};
use aft_engine::bash_background::process::is_process_alive as engine_is_process_alive;
use aft_engine::{
    compress as engine_compress, engram_catalog as engine_engram_catalog,
    list_surfaces as engine_list_surfaces, ort_pin as engine_ort_pin,
    query_shape as engine_query_shape, secret as engine_secret,
    secret_proxy as engine_secret_proxy, url_fetch as engine_url_fetch,
    worker_jail_canary as engine_worker_jail_canary,
};

use aft::compress::generic::{ceil_char_boundary, floor_char_boundary};
use aft::engram_catalog::harness_label;
use aft::list_surfaces::search::skipped_files_envelope;
use aft_engine::compress::generic::{
    ceil_char_boundary as engine_ceil_char_boundary,
    floor_char_boundary as engine_floor_char_boundary,
};
use aft_engine::engram_catalog::harness_label as engine_harness_label;
use aft_engine::list_surfaces::search::skipped_files_envelope as engine_skipped_files_envelope;
