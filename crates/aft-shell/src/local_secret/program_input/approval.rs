//! The in-process plan for a program that has not received its password yet.

use super::{Handoff, Opened, ProgramInput, Reason};
use crate::bash_background::BgTaskRegistry;
use crate::local_secret::approval::{Approved, Broker, Context};
use crate::local_secret::cards::CardDb;
use crate::local_secret::refusal::Refusal;
use crate::local_secret::statement::{program_input, Request};
use crate::local_secret::sudo_approval::Folder;
use crate::protocol::Response;
use crate::secret::vault::Material;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use subc_protocol::scope::ScopeStamp;

#[derive(Clone, PartialEq, Eq)]
pub struct Start {
    pub input: ProgramInput,
    pub workdir: PathBuf,
    pub path: OsString,
    pub storage: PathBuf,
    pub project_root: PathBuf,
    pub request_id: String,
    pub command: String,
    pub session: String,
    pub purpose: Option<String>,
    pub authorization: ScopeStamp,
    pub lifetime: ScopeStamp,
}

pub struct Plan {
    start: Start,
    folder: Folder,
    opened: Arc<Opened>,
    request: Request,
    start_id: String,
}

impl Start {
    pub fn prepare(self) -> Result<Arc<Plan>, Reason> {
        crate::local_secret::authorization::for_call(&self.authorization, &self.lifetime)
            .ok_or(Reason::Interrupted)?;
        let opened = Opened::inspect(&self.input, &self.workdir, &self.path, &self.storage)?;
        let folder = Folder::of(&opened.workdir).ok_or(Reason::Unverified)?;
        let mut id = [0; 16];
        getrandom::fill(&mut id).map_err(|_| Reason::Other(Refusal::SecretApprovalUnavailable))?;
        let start_id = format!("{:032x}", u128::from_be_bytes(id));
        let request = Request::program_input(
            &self.authorization,
            &self.input.label,
            program_input::Target::new(
                utf8(&opened.resolved)?,
                utf8(&opened.written)?,
                opened.sha256.clone(),
                self.input.args.clone(),
                utf8(&opened.workdir)?,
                start_id.clone(),
                self.purpose.as_deref(),
            ),
        )?;
        Ok(Arc::new(Plan {
            start: self,
            folder,
            opened: Arc::new(opened),
            request,
            start_id,
        }))
    }
}

fn utf8(path: &Path) -> Result<String, Reason> {
    path.to_str().map(str::to_owned).ok_or(Reason::Unshowable)
}

impl Plan {
    pub fn retry(&self) -> Result<Arc<Self>, Reason> {
        self.start.clone().prepare()
    }

    pub fn refusal(&self, id: &str, reason: Reason) -> Response {
        let (code, text) =
            super::refusal(reason, &self.start.input.program, &self.start.input.label);
        Response::error(id, code, text)
    }

    pub fn broker(&self, db: CardDb) -> Result<(Broker, Request), Reason> {
        let authorization = crate::local_secret::authorization::for_call(
            &self.start.authorization,
            &self.start.lifetime,
        )
        .ok_or(Reason::Interrupted)?;
        let context = Context {
            stamp: self.start.authorization.clone(),
            project_root: self.start.project_root.clone(),
            session: self.start.session.clone(),
            task_id: None,
            approval_waits: None,
            argv: std::iter::once(utf8(&self.opened.written)?)
                .chain(self.start.input.args.iter().cloned())
                .collect(),
            workdir: utf8(&self.opened.workdir)?,
            purpose: self
                .start
                .purpose
                .as_deref()
                .unwrap_or("Not specified.")
                .into(),
        };
        let broker = Broker::production_sudo(context, db, authorization).map_err(Reason::Other)?;
        Ok((broker, self.request.clone()))
    }

    pub(in crate::local_secret) fn check(&self, current: &Start) -> Result<(), Reason> {
        if self.start != *current
            || Folder::of(&current.workdir).as_ref() != Some(&self.folder)
            || !self.opened.unchanged()
            || !self.opened.written_matches()
            || super::target::find(
                &current.input.program,
                &self.opened.workdir,
                &current.path,
                &current.storage,
            )
            .ok()
            .as_ref()
                != Some(&self.opened.written)
        {
            return Err(Reason::Unverified);
        }
        Ok(())
    }

    pub(in crate::local_secret) fn handoff(
        &self,
        approved: Approved<Material>,
        lost: tokio::sync::watch::Receiver<bool>,
        registry: &BgTaskRegistry,
        session_dir: &Path,
    ) -> Result<Handoff, Reason> {
        let stamp = &self.start.authorization;
        let authorization =
            crate::local_secret::authorization::for_call(stamp, &self.start.lifetime)
                .ok_or(Reason::Interrupted)?;
        let material = crate::local_secret::sudo::run_async(approved.deliver(|material| {
            if std::str::from_utf8(material.expose())
                .map_err(|_| Reason::Unusable)?
                .is_empty()
            {
                return Err(Reason::TooShort(1));
            }
            registry.set_local_secret_scrubbing(true);
            registry
                .register_local_secret_mask_in(
                    &self.start.session,
                    stamp,
                    &self.start_id,
                    material.expose(),
                    Some(session_dir),
                )
                .map_err(Reason::Other)?;
            Ok(material)
        }))
        .map_err(Reason::Other)??;
        Ok(Handoff {
            opened: Arc::clone(&self.opened),
            input: self.start.input.clone(),
            material,
            stamp: stamp.clone(),
            authorization,
            lost,
            notice: None,
        })
    }
}
