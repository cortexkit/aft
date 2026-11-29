mod changed_files;
mod exec_remote;
#[cfg(unix)]
mod folder_grants;
#[cfg(unix)]
mod memory;
#[cfg(unix)]
mod sandbox_policy;
#[cfg(target_os = "linux")]
mod task_scope;
mod workspace_contract;
#[test]
fn head_tail_decisions_skip_whole_file_reads_they_cannot_use() {
    aft_shell::bash_rewrite::rules::preflight_tests::head_tail_decisions_skip_whole_file_reads_they_cannot_use(
        |root| {
            crate::context::AppContext::new(
                crate::context::default_language_provider_factory(),
                crate::config::Config {
                    project_root: Some(root.to_path_buf()),
                    experimental_bash_rewrite: true,
                    ..Default::default()
                },
            )
        },
        |ctx, root| {
            ctx.hashline_bindings().register(
                root,
                crate::protocol::DEFAULT_SESSION_ID.to_string(),
                crate::hashline::integration::RegistrationRequest {
                    configured_enabled: true,
                    edit_slot_survives: true,
                    read_slot_survives: true,
                },
            );
        },
    );
}

#[cfg(unix)]
#[tokio::test]
async fn an_awaited_finish_without_a_pointer_does_not_wait_for_sqlite() {
    crate::bash_background::registry::awaited_work::an_awaited_finish_without_a_pointer_does_not_wait_for_sqlite(|root| {
        let app = crate::context::App::default_shared();
        let ctx = crate::context::AppContext::from_app(
            app.clone(),
            crate::config::Config {
                project_root: Some(root.into()),
                storage_dir: Some(root.into()),
                ..Default::default()
            },
        );
        let database = root.join("aft.db");
        (ctx.bash_background().clone(), move || app.open_db(&database).unwrap())
    }).await;
}
