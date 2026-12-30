#[cfg(unix)]
use aft_base::{bounded_io, config, config_resolve, executable_cache, harness, protocol};
use aft_engine::{access_policy, test_bridge::test_env};
#[cfg(unix)]
use aft_engine::{bash_permissions, config_live, db, sandbox_spawn};
use aft_subc::testing::git_test_support;
#[cfg(unix)]
use aft_tools::commands;

#[path = "../../src/subc/test_root_fixture.rs"]
mod test_root_fixture;

mod fixture_io {
    use aft_base::bounded_io::{self, Budget};
    use std::{future::Future, time::Duration};

    // Permission and grant tests use real paths. Filesystem latency should not
    // decide whether a policy check reaches its assertion on a slow runner.
    pub(super) const ACCESS_CAP: Duration = Duration::from_secs(60);

    pub(super) fn enter() -> bounded_io::Scope {
        bounded_io::enter(Some(
            Budget::after(ACCESS_CAP).with_access_budget(ACCESS_CAP),
        ))
    }

    pub(super) fn tool<T>(call: impl Future<Output = T>) -> impl Future<Output = T> {
        aft_subc::testing::with_tool_access_budget_for_test(ACCESS_CAP, call)
    }
}

mod prelude {
    pub(crate) use aft_base::{
        policy_path::policy_path,
        protocol::{RawRequest, Response},
    };
    pub(crate) use aft_engine::db::access_asks::AskKey;
    pub(crate) use aft_engine::{
        access_policy::{
            AccessGrant, AccessOperation, AccessPolicy, AskRoute, GrantKind, HeadPolicy,
        },
        context::{AppContext, Executor},
        db::{
            access_asks::{self as asks, Permission},
            access_grants as store,
        },
        executor::Lane,
        path_identity::ProjectRootId,
        sandbox_spawn::{AuthenticatedPrincipal, PrincipalTrust},
    };
    pub(crate) use aft_subc::testing::{
        access_grants, active_tool_call_is_registered, bash, call_policy, cancel_active_tool_call,
        cancel_all_active_tool_calls, codemode, control_flags, drain, handle_tool_call,
        permissions, persistence, remote_policy, route_key, standalone, tool_provider,
        wire::{WriterFrame, WriterSender},
        ActiveToolCalls, BindTrust, DecodedFrame, DeferredResponseSender, DispatchFn,
        DispatchPathMetrics, PendingDeferredSetups, PersistentCancelSignal, ReclaimedRoutes,
        RouteChannel, RouteIdentity, RouteIdentityData, BASH_ELICITATION_CREATE_METHOD,
    };
    #[cfg(unix)]
    pub(crate) use aft_subc::{
        subc::SubcError,
        testing::{
            readiness, run_module_loop, run_scope, scope_describe, ModuleLoopExit, QuiescedLsp,
            HELLO_CORR, MODULE_RUNTIME_STACK_BYTES,
        },
    };
    pub(crate) use aft_tools::run_tool_call::{finish_tool_call_response, PhaseTrace};
    pub(crate) use serde_json::{json, Value};
    pub(crate) use std::future::Future;
    #[cfg(unix)]
    pub(crate) use std::sync::atomic::AtomicU64;
    pub(crate) use std::{
        collections::HashMap,
        path::{Path, PathBuf},
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex as StdMutex, OnceLock,
        },
        time::{Duration, Instant},
    };
    pub(crate) use subc_protocol::{
        scope::ScopeSelector, Frame, FrameType, Principal, PROTOCOL_VERSION,
    };
    #[cfg(unix)]
    pub(crate) use subc_protocol::{
        session::{ModuleControlCommand, ModuleControlRequest},
        Flags, Priority, RouteTarget,
    };
    #[cfg(unix)]
    pub(crate) use subc_transport::{read_frame, write_frame};
    pub(crate) use tokio::sync::{mpsc, oneshot, Notify};
}

// Keep the libtest names stable when moving suites out of the library harness.
mod subc {
    mod access_grants {
        mod sweep {
            mod tests;
        }
        mod tests;
    }
    mod consent {
        mod tests;
    }
    mod secret_consent {
        mod tests;
        #[cfg(unix)]
        #[path = "secret_proxy_vault_tests.rs"]
        mod vault_tests;
    }
}

#[cfg(unix)]
mod secret_proxy {
    mod tests {
        // The proxy client starts the current harness with this exact test name.
        #[test]
        fn client_child() {
            aft_net::secret_proxy::tests::client_child();
        }
    }
}
