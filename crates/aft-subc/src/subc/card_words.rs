//! AFT's wording for approval filings and the optional wire extension.

use super::{ConsentCall, ConsentError, ConsentTransport};
use cortexkit_causes::{Phrase, PhraseDefinition, StaticPhraseDefinition, StaticValueSpec, Text};
use serde_json::{json, Value};
use std::future::Future;
use subc_client_rs::CatalogEntry;

pub(super) const CAPABILITY: &str = "card-words/v1";

#[cfg(test)]
pub(crate) mod tests;

pub(super) fn advertised(entries: &[CatalogEntry]) -> bool {
    entries
        .iter()
        .find(|entry| entry.module_id == super::consent::CINGULATE_MODULE_ID)
        .and_then(|entry| aft_base::protocol::catalog_presence::capability_claim(entry, CAPABILITY))
        .unwrap_or(false)
}

/// Send words only to a peer that advertises them. A refusal with code
/// `elicitation_invalid_request` leaves no card; a lost reply might not.
pub(crate) async fn file<F>(
    transport: &dyn ConsentTransport,
    mut call: ConsentCall,
    send: impl Fn(ConsentCall) -> F,
) -> Result<Value, ConsentError>
where
    F: Future<Output = Result<Value, ConsentError>>,
{
    if call.method == "consent.request" {
        if let Some(words) = call.params.as_object_mut().and_then(|p| p.remove("words")) {
            if matches!(
                call.params["kind"].as_str(),
                Some("tool_permission" | "macos_permission" | "consent")
            ) && transport.supports_card_words(call.timeout).await
            {
                let mut worded = call.clone();
                worded.params["words"] = words;
                match send(worded).await {
                    Err(ConsentError::Refused { code, .. })
                        if code == "elicitation_invalid_request" => {}
                    result => return result,
                }
            }
        }
    }
    send(call).await
}

pub(crate) struct CardText {
    pub english: String,
    pub words: Option<Text>,
}

impl CardText {
    pub(crate) fn as_written(english: &str) -> Self {
        Self {
            english: english.into(),
            words: Some(Text::AsWritten),
        }
    }
}

pub(crate) struct Wording {
    definition: StaticPhraseDefinition,
    english: &'static [&'static str],
}

impl Wording {
    pub(crate) const fn literal(&self) -> &'static str {
        self.english[0]
    }

    pub(super) fn suffix(&self) -> &'static str {
        self.english[self.english.len() - 1]
    }

    pub(crate) fn fixed_len(&self) -> usize {
        self.english.iter().map(|part| part.chars().count()).sum()
    }

    pub(crate) fn fixed(&self) -> CardText {
        self.text([])
    }

    pub(crate) fn names(&self, names: &[&str]) -> CardText {
        self.text(
            names
                .iter()
                .map(|name| (name.to_string(), cortexkit_causes::Value::name(*name))),
        )
    }

    pub(crate) fn text(
        &self,
        values: impl IntoIterator<Item = (String, cortexkit_causes::Value)>,
    ) -> CardText {
        let mut english = self.literal().to_owned();
        let mut phrase = Phrase::new(self.definition.code);
        let mut values = values.into_iter();
        for (spec, suffix) in self.definition.values.iter().zip(&self.english[1..]) {
            let (display, value) = values.next().expect("every card phrase value is supplied");
            english.push_str(&display);
            english.push_str(suffix);
            phrase = phrase.with_value(spec.name, value);
        }
        debug_assert!(values.next().is_none());
        let text = Text::Phrase(phrase);
        CardText {
            english,
            words: text.check().ok().map(|()| text),
        }
    }
}

macro_rules! wordings {
    ($($id:ident : $code:literal, $place:literal, $about:literal, [$($english:literal),+], [$($value:expr),*];)+) => {
        $(pub(crate) const $id: Wording = Wording {
            definition: StaticPhraseDefinition::new($code, $place, $about).with_values(&[$($value),*]),
            english: &[$($english),+],
        };)+

        pub(in crate::subc) fn definitions() -> impl Iterator<Item = PhraseDefinition> {
            [$(&$id),+].into_iter().map(|wording| (&wording.definition).into())
        }
    };
}

const fn name(key: &'static str) -> StaticValueSpec {
    StaticValueSpec::new(key, cortexkit_causes::ValueType::Name)
}

wordings! {
    SANDBOX_ESCAPE_AGENT_WRITABLE: "sandbox_escape_agent_writable", "sentence", "Note below an outside-the-sandbox command when a Fonso could change a program it might start.", ["You're asked each time, because a Fonso could change a program that this command may start."], [];
    READ_TREE: "permission_read_tree", "sentence", "Reason for permission to read a folder tree.", ["Covers reading everything in this folder and the folders in it. Places that are always closed, such as saved logins, stay closed."], [];
    READ_FILE: "permission_read_file", "sentence", "Reason for permission to read one file.", ["Covers reading this file only."], [];
    WRITE_TREE: "permission_write_tree", "sentence", "Reason for permission to read and change a folder tree.", ["Covers reading and changing everything in this folder and the folders in it. Places that are always closed, such as saved logins, stay closed."], [];
    WRITE_FILE: "permission_write_file", "sentence", "Reason for permission to read and change one file.", ["Covers reading and changing this file only."], [];
    SHELL: "permission_bash", "sentence", "Reason for permission to run a shell command.", ["This command needs your permission."], [];
    ONLY_THIS_PROGRAM_RUNS_OUTSIDE: "only_this_program_runs_outside", "sentence", "First line of the note under the command on a sandbox escape card for one program.", ["Only this program runs outside the sandbox. The rest of the command stays inside."], [];
    PROGRAM_DOOR_ANY_FOLDER: "program_door_can_open_any_folder", "sentence", "Warning in the note under the command on a sandbox escape card for a program that can open any folder.", ["\"", "\" can open any folder on this computer for a command."], [name("program")];
    PROGRAM_DOOR_WHOLE_LOGIN: "program_door_can_change_whole_login", "sentence", "Warning in the note under the command on a sandbox escape card for a program with all of the person's login privileges.", ["\"", "\" can change everything that your login can change."], [name("program")];
    PROGRAM_DOOR_PROJECT_CODE: "program_door_runs_project_code", "sentence", "Warning in the note under the command on a sandbox escape card for a program that can run project code.", ["\"", "\" runs files from this project. With \"Always allow\", a Fonso can run anything outside the sandbox through it."], [name("program")];
    PROGRAM_DOOR_PROJECT_FILES: "program_door_runs_project_files", "sentence", "Warning in the note under the command on a sandbox escape card for a program that can run project code, when the card does not offer to allow it always.", ["\"", "\" runs files from this project."], [name("program")];
    PROGRAM_DOOR_PIN_CHANGED: "program_door_pin_changed", "sentence", "Last line of the note on a sandbox escape card when a previously allowed program has changed.", ["\"", "\" has changed since you allowed it."], [name("program")];
    ROW_READ_FILE: "permission_row_read_file", "label", "Line below the path of a read-only file grant on the Permissions page.", ["read the file ", ""], [name("file")];
    ROW_READ_TREE: "permission_row_read_tree", "label", "Line below the path of a read-only folder grant on the Permissions page.", ["read files in ", ""], [name("folder")];
    ROW_WRITE_FILE: "permission_row_write_file", "label", "Line below the path of a read-and-write file grant on the Permissions page.", ["read and change the file ", ""], [name("file")];
    ROW_WRITE_TREE: "permission_row_write_tree", "label", "Line below the path of a read-and-write folder grant on the Permissions page.", ["read and change files in ", ""], [name("folder")];
    ROW_PROGRAMS: "permission_row_programs", "label", "Line below the project name of a program grant on the Permissions page.", ["Can run outside the sandbox: ", ""], [StaticValueSpec::new("programs", cortexkit_causes::ValueType::Names)];
    ROW_PROGRAMS_WITH_CHECKOUTS: "permission_row_programs_with_checkouts", "label", "Line below the project name of a program grant that also covers checkouts on the Permissions page.", ["Can run outside the sandbox: ", ". Also in these checkouts: ", ""], [StaticValueSpec::new("programs", cortexkit_causes::ValueType::Names), StaticValueSpec::new("checkouts", cortexkit_causes::ValueType::Names)];
    ROW_REMOTE_READ: "permission_row_remote_read", "label", "Line below the path of a remote read-only folder grant on the Permissions page; names the Fonso and its computer.", ["", " on ", ", read only"], [StaticValueSpec::thing("agent", "fonso"), name("computer")];
    ROW_REMOTE_WRITE: "permission_row_remote_write", "label", "Line below the path of a remote read-and-write folder grant on the Permissions page; names the Fonso and its computer.", ["", " on ", ", read and change"], [StaticValueSpec::thing("agent", "fonso"), name("computer")];
    REMOTE_READ: "permission_remote_read", "sentence", "Reason for a Fonso on another computer to read a folder.", ["", " on ", " wants to read files in ", "."], [name("agent"), name("computer"), name("folder")];
    REMOTE_WRITE: "permission_remote_write", "sentence", "Reason for a Fonso on another computer to read and edit a folder.", ["", " on ", " wants to read and edit files in ", "."], [name("agent"), name("computer"), name("folder")];
    MACOS_STEPS: "permission_macos_steps", "sentence", "Instructions for allowing a program to read a folder in macOS System Settings.", ["In System Settings → Privacy & Security → Files and Folders, allow ", " to access this folder. Then try again."], [name("program")];
    COMMAND: "local_secret_command", "label", "Label for the command that needs local credentials.", ["Command"], [];
    FOLDER: "local_secret_folder", "label", "Label for the folder where the command runs.", ["Folder"], [];
    PURPOSE: "local_secret_purpose", "label", "Label for the Fonso's own explanation of the command.", ["The Fonso says"], [];
    EXPECTS: "local_secret_expects", "label", "Label for the Fonso's description of what sudo will do.", ["What the Fonso expects to happen"], [];
    UNDOABLE: "local_secret_undoable", "label", "Label introducing the Fonso's claim about whether sudo can be undone.", ["Can it be undone, according to the Fonso?"], [];
    UNDOABLE_YES: "local_secret_undoable_yes", "value", "The Fonso says the command can be undone.", ["Yes"], [];
    UNDOABLE_NO: "local_secret_undoable_no", "value", "The Fonso says the command cannot be undone.", ["No"], [];
    UNDOABLE_UNKNOWN: "local_secret_undoable_unknown", "value", "The Fonso does not know whether the command can be undone.", ["The Fonso doesn't know"], [];
    SUDO_TITLE: "local_secret_sudo_title", "title", "Title asking for a one-use sudo password on a computer.", ["Type the password to run a command as the administrator on ", "?"], [name("computer")];
    SUDO_PROMPT: "local_secret_sudo_prompt", "sentence", "Warning shown when asking for a sudo password.", ["Runs as the administrator and outside the sandbox, with full access to the whole computer. The password is used for this command only, and the Fonso never sees it."], [];
    SUDO_PASSWORD: "local_secret_sudo_password", "label", "Label of the password input for a sudo user on a computer.", ["Password for ", " on ", ""], [name("user"), name("computer")];
    SUDO_CONSENT_TITLE: "sudo_consent_title", "title", "Title asking to run one command as administrator on a computer.", ["Run a command as the administrator on ", "?"], [name("computer")];
    SUDO_CONSENT_ACCESS: "sudo_consent_full_access", "sentence", "Warning about the access given to an administrator command.", ["The command gets full access to the whole computer."], [];
    SUDO_CONSENT_FINGERPRINT: "sudo_consent_fingerprint", "sentence", "Warning about administrator access and the Mac's authentication window.", ["The command gets full access to the whole computer. After your yes, your Mac asks for your fingerprint or password there."], [];
    SUDO_CONSENT_RUN: "sudo_consent_run_once", "label", "Choice to run one administrator command.", ["Run once"], [];
    SUDO_CONSENT_DENY: "sudo_consent_dont_run", "label", "Choice not to run an administrator command.", ["Don't run"], [];
    SSH_TITLE: "local_secret_ssh_title", "title", "Title asking to allow an ssh login.", ["Allow logging in with SSH?"], [];
    SSH_PROMPT: "local_secret_ssh_prompt", "sentence", "Question asking to use an ssh key to log in as the named user at the named host.", ["Log in to ", "@", " with your SSH key?"], [name("user"), name("host")];
    SSH_ALLOWS: "local_secret_ssh_allows", "label", "Label for the fact explaining the access an ssh login gives.", ["What a yes allows"], [];
    SSH_SHELL: "local_secret_ssh_shell", "value", "Fact explaining that ssh gives the Fonso a shell on a host as a user.", ["After logging in, the Fonso can run any command on ", " as ", "."], [name("host"), name("user")];
    SSH_PASSPHRASE_TITLE: "local_secret_ssh_passphrase_title", "title", "Title asking for the passphrase to a key used for an ssh login.", ["Type the password of the SSH key ", " to log in to ", "@", "?"], [name("file"), name("user"), name("host")];
    SSH_PASSPHRASE_PROMPT: "local_secret_ssh_passphrase_prompt", "sentence", "Explains custody of the passphrase and the shell access that an ssh login gives.", ["The Agent Foundational Toolkit gets the password and unlocks the SSH key with it. Neither the Fonso nor the SSH program ever sees it. After logging in, the Fonso can run any command on ", " as ", "."], [name("host"), name("user")];
    SSH_PASSPHRASE: "local_secret_ssh_passphrase", "label", "Label of the passphrase input for a key file.", ["Password of the SSH key ", ""], [name("file")];
    GIT_PUSH_TITLE: "local_secret_git_push_title", "title", "Title asking to allow a git push.", ["Allow uploading changes with Git?"], [];
    GIT_PUSH_PROMPT: "local_secret_git_push_prompt", "sentence", "Question asking to use saved credentials to push to a git repository.", ["Let Git upload changes to ", " with your saved sign-in?"], [name("repository")];
    GIT_FETCH_TITLE: "local_secret_git_fetch_title", "title", "Title asking to allow a git fetch.", ["Allow downloading with Git?"], [];
    GIT_FETCH_PROMPT: "local_secret_git_fetch_prompt", "sentence", "Question asking to use saved credentials to fetch from a git repository.", ["Let Git download from ", " with your saved sign-in?"], [name("repository")];
    GIT_HOW: "local_secret_git_how", "label", "Label for the fact explaining how saved git sign-in is used.", ["How it works"], [];
    GIT_TOKEN: "local_secret_git_token", "value", "Fact explaining which host receives the saved git sign-in and that git never sees the token.", ["Git itself never sees your sign-in. The Agent Foundational Toolkit adds it only to requests to ", "."], [name("host")];
    SEND: "local_secret_send", "button", "Answer sending the typed password or passphrase for this command.", ["Send"], [];
    DECLINE: "local_secret_decline", "button", "Answer declining use of a local credential.", ["Decline"], [];
    ONCE: "local_secret_allow_once", "button", "Answer allowing use of a local credential once.", ["Allow once"], [];
    HOUR: "local_secret_allow_hour", "button", "Answer allowing use of a local credential for one hour.", ["Allow for an hour"], [];
    LEGACY_HOURS: "local_secret_allow_hours", "button", "Answer allowing use of a local credential for the stated number of hours.", ["Allow for ", " hour"], [StaticValueSpec::new("hours", cortexkit_causes::ValueType::Count)];
    SESSION: "local_secret_allow_session", "button", "Answer allowing use of a local credential for the current session.", ["Allow until this chat ends"], [];
}

/// Reuse the wording of a recorded filesystem or shell ask without changing
/// its stored body. An older or unknown reason stays English.
pub(super) fn describe_permission(params: &mut Value) {
    if params["kind"] != "tool_permission"
        || params.get("words").is_some()
        || params.get("no_answer").is_some()
    {
        return;
    }
    for wording in [READ_TREE, READ_FILE, WRITE_TREE, WRITE_FILE, SHELL] {
        if params["reason"] == wording.literal() {
            describe(params, "reason", &wording.fixed());
            break;
        }
    }
}

pub(super) fn describe(params: &mut Value, field: &str, text: &CardText) {
    if let Some(words) = &text.words {
        params["words"] = json!({field: words});
    }
}
