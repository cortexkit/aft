use super::*;

mod environment;
mod logins;
mod options;
mod services;

use self::{environment as e, logins as l, options as o, services as s};
use e::env;
use Broad::{AnyFolder, RunsProjectCode, WholeLogin};
use EnvName::{Exact as N, Prefix as P};
use Group::*;
use Subcommand::{Exact as C, Prefix as Starts, Sequence as Seq};

const AUTH_LOGIN: &[Subcommand] = &[Seq(&["auth", "login"])];
const LOGIN: &[Subcommand] = &[C("login")];
const CONFIGURE: &[Subcommand] = &[C("configure")];
const NODE_LOGIN: &[Subcommand] = &[C("login"), C("adduser")];
const PROVIDER_LOGINS: &[&str] = &["aws", "gcloud", "az"];

// Buildah's persistent pre-run hook re-execs in a user namespace, except for
// these commands. See cmd/buildah/main.go (before) and cmd/buildah/sftp.go.
const BUILDAH_NAMESPACE: CallRule = CallRule::Except(&[
    C("help"),
    C("version"),
    C("mount"),
    C("mount-sshfs"),
    C("umount-sshfs"),
]);

// kubernetes/kubectl pkg/cmd/util/helpers.go wraps the transport error from
// kubernetes/client-go plugin/pkg/client/auth/exec/exec.go.
const KUBECTL_FAILURE: &[&str] = &["Unable to connect to the server: getting credentials:"];
// vercel/vercel packages/cli/src/util/login/prompt-missing-credentials.ts,
// also asserted in packages/cli/test/unit/commands/deploy/anonymous.test.ts.
const VERCEL_FAILURE: &[&str] =
    &["No existing credentials found. Please run `vercel login` or pass \"--token\""];
// moby/moby client/errors.go, connectionFailed with an empty host. The form
// with an address is recognized by the socket path rather than this message.
const DOCKER_FAILURE: &[&str] =
    &["Cannot connect to the Docker daemon. Is the docker daemon running on this host?"];

const fn path(name: &'static str) -> PointingName {
    PointingName {
        name,
        kind: PointingKind::Path,
    }
}

const fn only(words: &'static [Subcommand]) -> CallRule {
    CallRule::Only(Only::Subcommands(words))
}

const fn invocation(name: &'static str) -> Invocation {
    Invocation {
        name,
        calls: CallRule::All,
        global_options: GlobalOptions::NONE,
        sign_in: &[],
        fast_path: false,
    }
}

const fn program(name: &'static str, group: Group) -> Program {
    Program {
        primary: invocation(name),
        alias: None,
        group,
        own_logins: &[],
        uses_logins: &[],
        outside_store: OutsideStore::None,
        env: EnvRules::NONE,
        own_namespace: None,
        privileged: false,
        service_places: &[],
        failure_hints: &[],
        broad: match group {
            Clouds | Infrastructure => &[WholeLogin],
            ContainersAndVms => &[AnyFolder],
            _ => &[],
        },
    }
}

macro_rules! row {
    ($group:ident, $name:literal $(, $field:ident: $value:expr)* $(,)?) => {
        Program { $($field: $value,)* ..program($name, $group) }
    };
    ($group:ident, $name:literal { $($call:ident: $setting:expr),* $(,)? } $(, $field:ident: $value:expr)* $(,)?) => {
        Program {
            primary: Invocation { $($call: $setting,)* ..invocation($name) },
            $($field: $value,)*
            ..program($name, $group)
        }
    };
}

/// Built-in program rows. An invocation alias shares its row's login and
/// environment rules but has its own command line grammar.
pub static PROGRAMS: &[Program] = &[
    row!(CodeHosts, "gh" { sign_in: AUTH_LOGIN }, own_logins: l::GH, outside_store: OutsideStore::Possible, env: e::GH),
    row!(CodeHosts, "glab" { sign_in: AUTH_LOGIN }, own_logins: l::GLAB, outside_store: OutsideStore::Possible, env: e::GLAB),
    row!(CodeHosts, "tea" { sign_in: &[Seq(&["login", "add"])] }, own_logins: l::TEA, env: env!(carrying: &[N("GITEA_TOKEN"), N("GITEA_SERVER_TOKEN")], choosing: &["GITEA_SERVER_URL"])),
    row!(Clouds, "aws" { global_options: o::AWS, sign_in: &[C("configure"), C("login"), Seq(&["sso", "login"])] }, own_logins: l::AWS, env: e::AWS),
    row!(Clouds, "sam" { global_options: o::AWS }, uses_logins: PROVIDER_LOGINS, env: e::AWS, broad: &[WholeLogin, RunsProjectCode]),
    row!(Clouds, "cdk" { global_options: o::AWS }, uses_logins: PROVIDER_LOGINS, env: env!(carrying: &[N("CDK_CONTEXT_JSON"), N("CDK_DEFAULT_ACCOUNT"), N("CDK_DEFAULT_REGION")], inherits: &[e::AWS]), broad: &[WholeLogin, RunsProjectCode]),
    row!(Clouds, "eksctl", uses_logins: &["aws", "kubectl"], env: env!(inherits: &[e::AWS, e::KUBE])),
    row!(Clouds, "copilot", uses_logins: &["aws"], env: e::AWS),
    row!(Clouds, "gcloud" { global_options: o::GCLOUD, sign_in: &[C("init"), Seq(&["auth", "login"]), Seq(&["auth", "application-default", "login"]), Seq(&["auth", "activate-service-account"])] }, own_logins: l::GCLOUD, env: e::GCLOUD),
    row!(Clouds, "gsutil" { sign_in: &[C("config")] }, own_logins: l::GSUTIL, uses_logins: &["gcloud"], env: env!(pointing: &[path("BOTO_CONFIG"), PointingName { name: "BOTO_PATH", kind: PointingKind::PathList }], inherits: &[e::GCLOUD])),
    row!(Clouds, "bq" { sign_in: &[C("init")] }, uses_logins: &["gcloud"], env: e::GCLOUD),
    row!(Clouds, "az" { sign_in: &[C("login"), C("init")] }, own_logins: l::AZ, env: e::AZURE),
    row!(Clouds, "azd" { sign_in: AUTH_LOGIN }, own_logins: l::AZD, uses_logins: &["az"], outside_store: OutsideStore::Possible, env: e::AZURE, broad: &[WholeLogin, RunsProjectCode]),
    row!(Clouds, "oci" { sign_in: &[Seq(&["setup", "config"]), Seq(&["session", "authenticate"])] }, own_logins: l::OCI, env: env!(carrying: &[N("OCI_CLI_KEY_CONTENT"), N("OCI_CLI_PASSPHRASE"), N("OCI_CLI_SECURITY_TOKEN_FILE"), N("OCI_CLI_ENDPOINT")], pointing: &[path("OCI_CLI_CONFIG_FILE"), path("OCI_CLI_KEY_FILE")], choosing: &["OCI_CLI_PROFILE", "OCI_CLI_REGION", "OCI_CLI_AUTH"])),
    row!(Clouds, "aliyun" { sign_in: CONFIGURE }, own_logins: l::ALIYUN, env: env!(carrying: &[N("ALIBABA_CLOUD_ACCESS_KEY_ID"), N("ALIBABA_CLOUD_ACCESS_KEY_SECRET"), N("ALIBABA_CLOUD_SECURITY_TOKEN"), N("ALIBABA_CLOUD_OIDC_TOKEN_FILE")], choosing: &["ALIBABA_CLOUD_PROFILE", "ALIBABA_CLOUD_REGION_ID"])),
    row!(Clouds, "doctl" { sign_in: &[Seq(&["auth", "init"])] }, own_logins: l::DOCTL, env: env!(carrying: &[N("DIGITALOCEAN_ACCESS_TOKEN")], choosing: &["DIGITALOCEAN_CONTEXT"])),
    row!(Clouds, "hcloud" { sign_in: &[Seq(&["context", "create"])] }, own_logins: l::HCLOUD, env: env!(carrying: &[N("HCLOUD_TOKEN"), N("HCLOUD_ENDPOINT")], pointing: &[path("HCLOUD_CONFIG")], choosing: &["HCLOUD_CONTEXT"])),
    row!(Clouds, "linode-cli" { sign_in: CONFIGURE }, own_logins: l::LINODE, env: env!(carrying: &[N("LINODE_CLI_TOKEN")], pointing: &[path("LINODE_CLI_CONFIG")])),
    row!(Clouds, "scw" { sign_in: &[C("init")] }, own_logins: l::SCW, env: env!(carrying: &[N("SCW_ACCESS_KEY"), N("SCW_SECRET_KEY"), N("SCW_API_URL")], pointing: &[path("SCW_CONFIG_PATH")], choosing: &["SCW_PROFILE", "SCW_DEFAULT_ORGANIZATION_ID", "SCW_DEFAULT_PROJECT_ID", "SCW_DEFAULT_REGION", "SCW_DEFAULT_ZONE"])),
    row!(Clouds, "civo" { sign_in: &[Seq(&["apikey", "add"])] }, own_logins: l::CIVO, env: env!(carrying: &[N("CIVO_TOKEN"), N("CIVO_API_KEY")], choosing: &["CIVO_REGION"])),
    row!(Clouds, "ibmcloud" { sign_in: LOGIN }, own_logins: l::IBM, env: env!(carrying: &[N("IBMCLOUD_API_KEY"), N("IBMCLOUD_CR_TOKEN")], pointing: &[path("IBMCLOUD_HOME")], choosing: &["IBMCLOUD_CR_PROFILE"])),
    row!(Clouds, "vultr-cli" { sign_in: &[Seq(&["config", "save"])] }, own_logins: l::VULTR, env: env!(carrying: &[N("VULTR_API_KEY")], pointing: &[path("VULTR_CONFIG")])),
    row!(Infrastructure, "kubectl" { global_options: o::KUBECTL }, own_logins: l::KUBE, env: e::KUBE, failure_hints: KUBECTL_FAILURE),
    row!(Infrastructure, "helm" { sign_in: &[Seq(&["registry", "login"])] }, own_logins: l::HELM, uses_logins: &["kubectl", "docker"], env: env!(pointing: &[path("HELM_REGISTRY_CONFIG")], choosing: &["HELM_KUBECONTEXT", "HELM_NAMESPACE"], inherits: &[e::KUBE]), broad: &[WholeLogin, RunsProjectCode]),
    row!(Infrastructure, "k9s", uses_logins: &["kubectl"], env: e::KUBE, broad: &[WholeLogin, RunsProjectCode]),
    row!(Infrastructure, "argocd" { sign_in: LOGIN }, own_logins: l::ARGOCD, uses_logins: &["kubectl"], env: env!(carrying: &[N("ARGOCD_AUTH_TOKEN"), N("ARGOCD_OPTS")], pointing: &[path("ARGOCD_CONFIG_DIR")], choosing: &["ARGOCD_SERVER", "ARGOCD_CONTEXT"], inherits: &[e::KUBE])),
    row!(Infrastructure, "flux", uses_logins: &["kubectl"], env: e::KUBE),
    row!(Infrastructure, "oc" { global_options: o::KUBECTL, sign_in: LOGIN }, uses_logins: &["kubectl"], env: e::KUBE),
    row!(Infrastructure, "terraform" { sign_in: LOGIN, global_options: GlobalOptions { with_value: &["-chdir"], ..GlobalOptions::NONE } }, own_logins: l::TERRAFORM, uses_logins: PROVIDER_LOGINS, env: e::TF, broad: &[WholeLogin, RunsProjectCode]),
    row!(Infrastructure, "tofu" { sign_in: LOGIN, global_options: GlobalOptions { with_value: &["-chdir"], ..GlobalOptions::NONE } }, own_logins: l::TOFU, uses_logins: PROVIDER_LOGINS, env: e::TF, broad: &[WholeLogin, RunsProjectCode]),
    row!(Infrastructure, "terragrunt" { sign_in: LOGIN }, uses_logins: &["terraform", "tofu", "aws", "gcloud", "az"], env: env!(carrying: &[P("TG_"), P("TERRAGRUNT_")], inherits: &[e::TF]), broad: &[WholeLogin, RunsProjectCode]),
    row!(Infrastructure, "pulumi" { sign_in: LOGIN }, own_logins: l::PULUMI, uses_logins: PROVIDER_LOGINS, env: env!(carrying: &[N("PULUMI_ACCESS_TOKEN"), N("PULUMI_CONFIG_PASSPHRASE"), N("PULUMI_CONFIG")], pointing: &[path("PULUMI_HOME"), path("PULUMI_CONFIG_PASSPHRASE_FILE")], choosing: &["PULUMI_STACK", "PULUMI_BACKEND_URL"], inherits: &[e::AWS, e::GCLOUD, e::AZURE]), broad: &[WholeLogin, RunsProjectCode]),
    row!(Infrastructure, "databricks" { sign_in: &[C("configure"), Seq(&["auth", "login"])] }, own_logins: l::DATABRICKS, uses_logins: &["az"], outside_store: OutsideStore::Possible, env: env!(carrying: &[N("DATABRICKS_TOKEN"), N("DATABRICKS_CLIENT_SECRET"), N("DATABRICKS_PASSWORD"), N("DATABRICKS_AUTH_STORAGE"), N("DATABRICKS_HOST")], pointing: &[path("DATABRICKS_CONFIG_FILE")], choosing: &["DATABRICKS_CONFIG_PROFILE", "DATABRICKS_ACCOUNT_ID"], inherits: &[e::AZURE])),
    row!(Infrastructure, "snow" { sign_in: &[Seq(&["connection", "add"])] }, own_logins: l::SNOW, outside_store: OutsideStore::Possible, env: env!(carrying: &[N("SNOWFLAKE_PASSWORD"), N("SNOWFLAKE_TOKEN"), N("SNOWFLAKE_PRIVATE_KEY_RAW"), N("SNOWFLAKE_PRIVATE_KEY_PASSPHRASE"), P("SNOWFLAKE_CONNECTIONS_")], pointing: &[path("SNOWFLAKE_HOME"), path("SNOWFLAKE_PRIVATE_KEY_FILE")], choosing: &["SNOWFLAKE_DEFAULT_CONNECTION_NAME", "SNOWFLAKE_ACCOUNT", "SNOWFLAKE_USER", "SNOWFLAKE_ROLE", "SNOWFLAKE_DATABASE", "SNOWFLAKE_SCHEMA", "SNOWFLAKE_WAREHOUSE"])),
    row!(Infrastructure, "snowsql", own_logins: l::SNOWSQL, outside_store: OutsideStore::Possible, env: env!(carrying: &[N("SNOWSQL_PWD"), N("SNOWSQL_PRIVATE_KEY_PASSPHRASE")], choosing: &["SNOWSQL_ACCOUNT", "SNOWSQL_USER", "SNOWSQL_ROLE", "SNOWSQL_DATABASE", "SNOWSQL_SCHEMA", "SNOWSQL_WAREHOUSE"])),
    row!(Hosting, "vercel" { sign_in: LOGIN }, own_logins: l::VERCEL, outside_store: OutsideStore::Possible, env: env!(carrying: &[N("VERCEL_TOKEN"), N("VERCEL_API_URL"), N("VERCEL_TOKEN_STORAGE")], choosing: &["VERCEL_ORG_ID", "VERCEL_PROJECT_ID", "VERCEL_SCOPE"]), broad: &[RunsProjectCode], failure_hints: VERCEL_FAILURE),
    row!(Hosting, "wrangler" { sign_in: LOGIN }, own_logins: l::WRANGLER, env: env!(carrying: &[N("CLOUDFLARE_API_TOKEN"), N("CLOUDFLARE_API_KEY"), N("CLOUDFLARE_EMAIL"), N("CF_API_TOKEN"), N("CF_API_KEY"), N("CF_EMAIL")], choosing: &["CLOUDFLARE_ACCOUNT_ID", "CLOUDFLARE_ENV", "WRANGLER_ENV"]), broad: &[RunsProjectCode]),
    row!(Hosting, "netlify" { sign_in: LOGIN }, own_logins: l::NETLIFY, env: env!(carrying: &[N("NETLIFY_AUTH_TOKEN"), N("NETLIFY_API_HOST"), N("NETLIFY_API_SCHEME")], choosing: &["NETLIFY_SITE_ID", "NETLIFY_ACCOUNT_ID"]), broad: &[RunsProjectCode]),
    row!(Hosting, "fly" { sign_in: &[Seq(&["auth", "login"]), Seq(&["auth", "signup"])] }, own_logins: l::FLY, env: env!(carrying: &[N("FLY_API_TOKEN"), N("FLY_ACCESS_TOKEN"), N("FLY_API_HOSTNAME")], pointing: &[path("FLY_CONFIG_DIR")], choosing: &["FLY_APP", "FLY_REGION"]), broad: &[RunsProjectCode]),
    row!(Hosting, "railway" { sign_in: LOGIN }, own_logins: l::RAILWAY, env: env!(carrying: &[N("RAILWAY_TOKEN"), N("RAILWAY_API_TOKEN")], choosing: &["RAILWAY_PROJECT_ID", "RAILWAY_ENVIRONMENT_ID", "RAILWAY_SERVICE_ID"]), broad: &[RunsProjectCode]),
    row!(Hosting, "heroku" { sign_in: &[C("login"), Seq(&["auth", "login"]), C("auth:login")] }, own_logins: l::HEROKU, outside_store: OutsideStore::Possible, env: env!(carrying: &[N("HEROKU_API_KEY"), N("HEROKU_API_HOST")], pointing: &[path("NETRC")], choosing: &["HEROKU_APP", "HEROKU_ORGANIZATION"])),
    row!(Hosting, "firebase" { sign_in: &[C("login"), C("login:ci"), C("login:add")] }, own_logins: l::FIREBASE, uses_logins: &["gcloud"], env: env!(carrying: &[N("FIREBASE_TOKEN")], choosing: &["GCLOUD_PROJECT", "FIREBASE_PROJECT"], inherits: &[e::GCLOUD]), broad: &[RunsProjectCode]),
    row!(Hosting, "supabase" { sign_in: LOGIN }, own_logins: l::SUPABASE, outside_store: OutsideStore::Possible, env: env!(carrying: &[N("SUPABASE_ACCESS_TOKEN"), N("SUPABASE_DB_PASSWORD"), N("SUPABASE_SERVICE_ROLE_KEY"), N("SUPABASE_ANON_KEY")], pointing: &[path("SUPABASE_HOME")], choosing: &["SUPABASE_PROJECT_ID", "SUPABASE_PROJECT_REF"]), broad: &[RunsProjectCode]),
    row!(Hosting, "render" { sign_in: LOGIN }, own_logins: l::RENDER, env: env!(carrying: &[N("RENDER_API_KEY"), N("RENDER_HOST")], pointing: &[path("RENDER_CLI_CONFIG_PATH"), path("RENDER_CLI_CONFIG_DIR")], choosing: &["RENDER_WORKSPACE"])),
    row!(Hosting, "eas" { sign_in: &[C("login"), C("account:login")] }, own_logins: l::EAS, env: env!(carrying: &[N("EXPO_TOKEN"), N("EXPO_API_URL")], pointing: &[path("EXPO_HOME")]), broad: &[RunsProjectCode]),
    row!(Hosting, "shopify" { sign_in: &[Seq(&["auth", "login"])] }, own_logins: l::SHOPIFY, outside_store: OutsideStore::Possible, env: env!(carrying: &[N("SHOPIFY_CLI_THEME_TOKEN"), N("SHOPIFY_CLI_PARTNERS_TOKEN"), N("SHOPIFY_CLI_ADMIN_AUTH_TOKEN"), N("SHOPIFY_FLAG_PASSWORD"), N("SHOPIFY_FLAG_CLIENT_SECRET")], choosing: &["SHOPIFY_FLAG_STORE", "SHOPIFY_FLAG_CLIENT_ID"]), broad: &[RunsProjectCode]),
    row!(Hosting, "stripe" { sign_in: &[C("login"), C("reauth")] }, own_logins: l::STRIPE, outside_store: OutsideStore::Possible, env: env!(carrying: &[N("STRIPE_API_KEY"), N("STRIPE_DEVICE_NAME")], choosing: &["STRIPE_PROJECT_NAME"])),
    row!(Hosting, "twilio" { sign_in: &[C("login"), Seq(&["profiles", "add"])] }, own_logins: l::TWILIO, outside_store: OutsideStore::Possible, env: env!(carrying: &[N("TWILIO_AUTH_TOKEN"), N("TWILIO_API_KEY"), N("TWILIO_API_SECRET")], choosing: &["TWILIO_ACCOUNT_SID", "TWILIO_PROFILE", "TWILIO_REGION", "TWILIO_EDGE"])),
    row!(Hosting, "sentry-cli" { sign_in: LOGIN }, own_logins: l::SENTRY, env: env!(carrying: &[N("SENTRY_AUTH_TOKEN"), N("SENTRY_API_KEY"), N("SENTRY_URL")], pointing: &[path("SENTRY_CONFIG_DIR")], choosing: &["SENTRY_ORG", "SENTRY_PROJECT"])),
    row!(Hosting, "modal" { sign_in: &[Seq(&["token", "new"]), Seq(&["token", "set"]), C("setup")] }, own_logins: l::MODAL, env: env!(carrying: &[N("MODAL_TOKEN_ID"), N("MODAL_TOKEN_SECRET"), N("MODAL_SERVER_URL")], pointing: &[path("MODAL_CONFIG_PATH")], choosing: &["MODAL_PROFILE", "MODAL_ENVIRONMENT"]), broad: &[RunsProjectCode]),
    row!(Hosting, "hf" { sign_in: AUTH_LOGIN }, own_logins: l::HF, env: env!(carrying: &[N("HF_TOKEN"), N("HUGGING_FACE_HUB_TOKEN"), N("HF_ENDPOINT"), N("HF_INFERENCE_ENDPOINT")], pointing: &[path("HF_HOME"), path("HF_TOKEN_PATH")])),
    row!(Hosting, "kaggle" { sign_in: &[C("auth"), C("config")] }, own_logins: l::KAGGLE, env: env!(carrying: &[N("KAGGLE_KEY"), N("KAGGLE_API_TOKEN")], pointing: &[path("KAGGLE_CONFIG_DIR")], choosing: &["KAGGLE_USERNAME"])),
    row!(Hosting, "wandb" { sign_in: LOGIN }, own_logins: l::WANDB, env: env!(carrying: &[N("WANDB_API_KEY"), N("WANDB_BASE_URL")], pointing: &[path("NETRC")], choosing: &["WANDB_ENTITY", "WANDB_PROJECT", "WANDB_MODE"]), broad: &[RunsProjectCode]),
    row!(Hosting, "neonctl" { sign_in: &[C("auth")] }, own_logins: l::NEON, env: env!(carrying: &[N("NEON_API_KEY")], choosing: &["NEON_PROJECT_ID", "NEON_ORG_ID"])),
    row!(Hosting, "turso" { sign_in: &[Seq(&["auth", "login"]), Seq(&["auth", "signup"])] }, own_logins: l::TURSO, env: env!(carrying: &[N("TURSO_API_TOKEN"), N("TURSO_AUTH_TOKEN")], choosing: &["TURSO_ORGANIZATION"])),
    row!(Hosting, "cloudflared" { sign_in: &[Seq(&["tunnel", "login"])] }, own_logins: l::CLOUDFLARED, env: env!(carrying: &[N("TUNNEL_TOKEN"), N("TUNNEL_TOKEN_FILE")], pointing: &[path("TUNNEL_ORIGIN_CERT"), path("TUNNEL_CRED_FILE")])),
    row!(Hosting, "ngrok" { sign_in: &[C("authtoken"), Seq(&["config", "add-authtoken"]), Seq(&["config", "add-api-key"])] }, own_logins: l::NGROK, env: env!(carrying: &[N("NGROK_AUTHTOKEN"), N("NGROK_API_KEY")])),
    row!(Hosting, "rclone" { sign_in: &[C("config"), C("authorize")] }, own_logins: l::RCLONE, env: env!(carrying: &[N("RCLONE_CONFIG_PASS"), N("RCLONE_PASSWORD_COMMAND"), P("RCLONE_CONFIG_")], pointing: &[path("RCLONE_CONFIG")])),
    row!(PasswordManagers, "op" { sign_in: &[C("signin"), Seq(&["account", "add"])] }, own_logins: l::OP, outside_store: OutsideStore::Possible, env: env!(carrying: &[N("OP_SERVICE_ACCOUNT_TOKEN"), N("OP_CONNECT_TOKEN"), N("OP_CONNECT_HOST"), P("OP_SESSION_")], pointing: &[path("OP_CONFIG_DIR")], choosing: &["OP_ACCOUNT"]), broad: &[RunsProjectCode]),
    row!(PasswordManagers, "bw" { sign_in: &[C("login"), C("unlock"), C("config")] }, own_logins: l::BW, env: env!(carrying: &[N("BW_SESSION"), N("BW_CLIENTID"), N("BW_CLIENTSECRET"), N("BW_PASSWORD")], pointing: &[path("BITWARDENCLI_APPDATA_DIR")])),
    row!(PasswordManagers, "vault" { sign_in: LOGIN }, own_logins: l::VAULT, outside_store: OutsideStore::Possible, env: env!(carrying: &[N("VAULT_TOKEN"), N("VAULT_ADDR"), N("VAULT_AGENT_ADDR"), N("VAULT_CACERT"), N("VAULT_CLIENT_KEY"), N("VAULT_CLIENT_CERT")], choosing: &["VAULT_NAMESPACE"])),
    row!(PasswordManagers, "bao" { sign_in: LOGIN }, own_logins: l::BAO, outside_store: OutsideStore::Possible, env: env!(carrying: &[N("BAO_TOKEN"), N("BAO_ADDR"), N("BAO_AGENT_ADDR"), N("BAO_CACERT"), N("BAO_CLIENT_KEY"), N("BAO_CLIENT_CERT"), N("VAULT_TOKEN"), N("VAULT_ADDR")], choosing: &["BAO_NAMESPACE"])),
    row!(PasswordManagers, "pass" { sign_in: &[C("init")] }, own_logins: l::PASS, env: env!(carrying: &[N("PASSWORD_STORE_GPG_OPTS"), N("PASSWORD_STORE_ENABLE_EXTENSIONS")], pointing: &[path("PASSWORD_STORE_DIR"), path("GNUPGHOME")]), broad: &[RunsProjectCode]),
    row!(PasswordManagers, "gopass" { sign_in: &[C("init"), C("setup")] }, own_logins: l::GOPASS, uses_logins: &["pass"], env: env!(carrying: &[N("GOPASS_GPG_OPTS")], pointing: &[path("GOPASS_CONFIG"), path("GNUPGHOME")])),
    row!(PasswordManagers, "doppler" { sign_in: LOGIN }, own_logins: l::DOPPLER, env: env!(carrying: &[N("DOPPLER_TOKEN"), N("DOPPLER_API_HOST")], pointing: &[path("DOPPLER_CONFIG_DIR")], choosing: &["DOPPLER_PROJECT", "DOPPLER_CONFIG"]), broad: &[RunsProjectCode]),
    row!(PasswordManagers, "infisical" { sign_in: LOGIN }, own_logins: l::INFISICAL, outside_store: OutsideStore::Possible, env: env!(carrying: &[N("INFISICAL_TOKEN"), N("INFISICAL_CLIENT_ID"), N("INFISICAL_CLIENT_SECRET"), N("INFISICAL_API_URL")], choosing: &["INFISICAL_ENV", "INFISICAL_PROJECT_ID", "INFISICAL_SECRET_PATH"]), broad: &[RunsProjectCode]),
    row!(PasswordManagers, "sops" { calls: CallRule::Only(Only::SopsDecrypt), global_options: o::SOPS }, own_logins: l::SOPS, uses_logins: &["aws", "az", "gcloud", "vault", "pass"], env: e::SOPS, broad: &[RunsProjectCode]),
    row!(PasswordManagers, "age" { calls: CallRule::Only(Only::AgeDecrypt), global_options: o::AGE }),
    row!(PasswordManagers, "ansible-vault", env: env!(carrying: &[N("ANSIBLE_VAULT_PASSWORD_FILE"), N("ANSIBLE_VAULT_IDENTITY_LIST"), N("ANSIBLE_CONFIG")]), broad: &[RunsProjectCode]),
    row!(Publishing, "npm" { calls: only(o::NPM_COMMANDS), global_options: o::NPM, sign_in: &[C("login"), C("logi"), C("adduser"), C("add-user"), C("addusr")], fast_path: true }, own_logins: l::NPM, env: e::NODE, broad: &[RunsProjectCode]),
    row!(Publishing, "pnpm" { calls: only(o::NODE_COMMANDS), global_options: o::PNPM, sign_in: NODE_LOGIN, fast_path: true }, own_logins: l::PNPM, uses_logins: &["npm"], env: e::NODE, broad: &[RunsProjectCode]),
    row!(Publishing, "yarn" { calls: only(o::NODE_COMMANDS), global_options: o::YARN, sign_in: NODE_LOGIN, fast_path: true }, own_logins: l::YARN, uses_logins: &["npm"], env: e::NODE, broad: &[RunsProjectCode]),
    row!(Publishing, "bun" { calls: only(o::BUN_COMMANDS), global_options: o::BUN, sign_in: NODE_LOGIN, fast_path: true }, uses_logins: &["npm"], env: e::NODE, broad: &[RunsProjectCode]),
    row!(Publishing, "cargo" { calls: only(o::CARGO_COMMANDS), global_options: o::CARGO, sign_in: LOGIN, fast_path: true }, own_logins: l::CARGO, outside_store: OutsideStore::Possible, env: e::CARGO, broad: &[RunsProjectCode]),
    row!(Publishing, "uv" { calls: only(&[C("publish")]), global_options: o::UV, fast_path: true }, own_logins: l::UV, uses_logins: &["twine"], outside_store: OutsideStore::Possible, env: env!(carrying: &[N("UV_PUBLISH_TOKEN"), N("UV_PUBLISH_USERNAME"), N("UV_PUBLISH_PASSWORD"), P("UV_INDEX_"), N("UV_PUBLISH_URL"), N("UV_KEYRING_PROVIDER")])),
    row!(Publishing, "poetry" { calls: only(&[C("publish")]), global_options: o::POETRY }, own_logins: l::POETRY, outside_store: OutsideStore::Possible, env: env!(carrying: &[P("POETRY_PYPI_TOKEN_"), P("POETRY_HTTP_BASIC_"), P("POETRY_REPOSITORIES_")], pointing: &[path("POETRY_CONFIG_DIR")]), broad: &[RunsProjectCode]),
    row!(Publishing, "twine" { calls: only(&[C("upload")]), global_options: o::TWINE }, own_logins: l::TWINE, outside_store: OutsideStore::Possible, env: env!(carrying: &[N("TWINE_USERNAME"), N("TWINE_PASSWORD"), N("TWINE_REPOSITORY_URL")], choosing: &["TWINE_REPOSITORY"])),
    row!(Publishing, "gem" { calls: only(o::GEM_COMMANDS), global_options: o::GEM, sign_in: &[C("signin")] }, own_logins: l::GEM, env: env!(carrying: &[N("GEM_HOST_API_KEY"), N("RUBYGEMS_HOST"), N("GEM_HOST_OTP_CODE")])),
    row!(Publishing, "vsce", outside_store: OutsideStore::Possible, env: env!(carrying: &[N("VSCE_PAT"), N("VSCE_USE_AZURE_IDENTITY")], inherits: &[e::AZURE]), broad: &[RunsProjectCode]),
    row!(Publishing, "ovsx", env: env!(carrying: &[N("OVSX_PAT"), N("OVSX_REGISTRY_URL")]), broad: &[RunsProjectCode]),
    row!(Publishing, "jf" { sign_in: &[C("config"), C("c")] }, own_logins: l::JF, env: env!(carrying: &[N("JFROG_CLI_ACCESS_TOKEN"), N("JFROG_CLI_PASSWORD"), N("JFROG_CLI_USER"), N("JFROG_CLI_OFFER_CONFIG")], pointing: &[path("JFROG_CLI_HOME_DIR")], choosing: &["JFROG_CLI_BUILD_NAME", "JFROG_CLI_BUILD_NUMBER", "JFROG_CLI_SERVER_ID" ]), broad: &[RunsProjectCode]),
    row!(ContainersAndVms, "docker" { sign_in: LOGIN }, own_logins: l::DOCKER, env: e::DOCKER, outside_store: OutsideStore::Possible, service_places: s::DOCKER, broad: &[AnyFolder, RunsProjectCode], failure_hints: DOCKER_FAILURE),
    row!(ContainersAndVms, "docker-compose", uses_logins: &["docker"], env: env!(carrying: &[N("COMPOSE_FILE"), N("COMPOSE_ENV_FILES"), N("COMPOSE_PROFILES")], choosing: &["COMPOSE_PROJECT_NAME"], inherits: &[e::DOCKER]), service_places: s::DOCKER, broad: &[AnyFolder, RunsProjectCode]),
    row!(ContainersAndVms, "podman" { sign_in: LOGIN }, own_logins: l::PODMAN, uses_logins: &["docker"], env: e::PODMAN, service_places: s::PODMAN, broad: &[AnyFolder, RunsProjectCode]),
    row!(ContainersAndVms, "buildah" { global_options: o::BUILDAH, sign_in: LOGIN }, uses_logins: &["podman", "docker"], env: e::BUILDAH, own_namespace: Some(BUILDAH_NAMESPACE), broad: &[AnyFolder, RunsProjectCode]),
    row!(ContainersAndVms, "nerdctl" { sign_in: LOGIN }, uses_logins: &["docker"], env: env!(pointing: &[path("CONTAINERD_ADDRESS"), path("NERDCTL_TOML")], choosing: &["CONTAINERD_NAMESPACE"], inherits: &[e::DOCKER]), service_places: s::CONTAINERD, broad: &[AnyFolder, RunsProjectCode]),
    row!(ContainersAndVms, "colima", env: env!(pointing: &[path("COLIMA_HOME")], choosing: &["COLIMA_PROFILE"], inherits: &[e::DOCKER]), service_places: s::COLIMA),
    row!(ContainersAndVms, "orb", service_places: s::ORBSTACK, broad: &[AnyFolder, RunsProjectCode]),
    row!(ContainersAndVms, "limactl", env: env!(pointing: &[path("LIMA_HOME")], choosing: &["LIMA_INSTANCE"]), service_places: s::LIMA, broad: &[AnyFolder, RunsProjectCode]),
    row!(ContainersAndVms, "minikube", env: env!(pointing: &[path("MINIKUBE_HOME")], choosing: &["MINIKUBE_PROFILE"], inherits: &[e::KUBE, e::DOCKER]), broad: &[AnyFolder, RunsProjectCode]),
    row!(ContainersAndVms, "kind", env: env!(carrying: &[N("KIND_EXPERIMENTAL_PROVIDER")], inherits: &[e::KUBE, e::DOCKER, e::PODMAN])),
    row!(ContainersAndVms, "vagrant", env: env!(carrying: &[N("VAGRANT_VAGRANTFILE"), N("VAGRANT_CWD"), N("VAGRANT_CLOUD_TOKEN")], pointing: &[path("VAGRANT_HOME")], choosing: &["VAGRANT_DEFAULT_PROVIDER"]), broad: &[AnyFolder, RunsProjectCode]),
    row!(ContainersAndVms, "prlctl", service_places: s::PARALLELS, broad: &[AnyFolder, RunsProjectCode]),
    row!(ContainersAndVms, "VBoxManage", env: env!(pointing: &[path("VBOX_USER_HOME")]), broad: &[AnyFolder, RunsProjectCode]),
    row!(ContainersAndVms, "multipass", service_places: s::MULTIPASS, broad: &[AnyFolder, RunsProjectCode]),
    row!(ContainersAndVms, "tart", env: env!(pointing: &[path("TART_HOME")], inherits: &[e::DOCKER])),
    row!(ContainersAndVms, "virsh", env: env!(carrying: &[N("LIBVIRT_DEFAULT_URI"), N("VIRSH_DEFAULT_CONNECT_URI")], pointing: &[path("LIBVIRT_AUTH_FILE")]), service_places: s::LIBVIRT),
    row!(Mac, "security", outside_store: OutsideStore::MacKeychain),
    row!(Mac, "codesign" { calls: CallRule::Only(Only::CodesignWithIdentity), global_options: o::CODESIGN, fast_path: true }, outside_store: OutsideStore::MacKeychain),
    row!(Mac, "notarytool" { sign_in: &[C("store-credentials")] },
        alias: Some(Invocation {
            calls: only(&[C("notarytool"), C("altool")]), global_options: o::XCRUN, fast_path: true,
            sign_in: &[Seq(&["notarytool", "store-credentials"]), Seq(&["altool", "--store-password-in-keychain"])],
            ..invocation("xcrun")
        }),
        outside_store: OutsideStore::MacKeychain,
    ),
    row!(Mac, "fastlane", own_logins: l::FASTLANE, outside_store: OutsideStore::MacKeychain, env: env!(carrying: &[N("FASTLANE_SESSION"), N("FASTLANE_PASSWORD"), N("FASTLANE_APPLE_APPLICATION_SPECIFIC_PASSWORD"), N("MATCH_PASSWORD"), N("APP_STORE_CONNECT_API_KEY"), N("APP_STORE_CONNECT_API_KEY_PATH")], choosing: &["FASTLANE_USER", "FASTLANE_TEAM_ID", "FASTLANE_ITC_TEAM_ID"]), broad: &[RunsProjectCode]),
    row!(Mac, "open", broad: &[RunsProjectCode]),
    row!(Linux, "systemctl" { calls: CallRule::Except(&[C("status"), C("show"), C("cat"), Starts("list-"), Starts("is-")]), global_options: o::SYSTEMCTL }, env: env!(carrying: &[N("SYSTEMD_BUS_ADDRESS"), N("DBUS_SESSION_BUS_ADDRESS"), N("DBUS_SYSTEM_BUS_ADDRESS")]), broad: &[AnyFolder]),
    row!(Linux, "pkexec", privileged: true),
    row!(Linux, "secret-tool", outside_store: OutsideStore::Possible),
    row!(Administrator, "sudo", privileged: true),
    row!(Administrator, "su", privileged: true),
    row!(Administrator, "doas", privileged: true),
    row!(Agents, "claude" { sign_in: AUTH_LOGIN }, own_logins: l::CLAUDE, uses_logins: PROVIDER_LOGINS, outside_store: OutsideStore::MacKeychain, env: env!(carrying: &[N("ANTHROPIC_API_KEY"), N("ANTHROPIC_AUTH_TOKEN"), N("ANTHROPIC_BASE_URL"), N("CLAUDE_CODE_OAUTH_TOKEN"), P("CLAUDE_CODE_USE_")], pointing: &[path("CLAUDE_CONFIG_DIR")], inherits: &[e::AWS, e::GCLOUD, e::AZURE]), broad: &[RunsProjectCode]),
    row!(Agents, "codex" { sign_in: LOGIN }, own_logins: l::CODEX, outside_store: OutsideStore::Possible, env: env!(carrying: &[N("OPENAI_API_KEY"), N("CODEX_API_KEY"), N("OPENAI_BASE_URL"), N("CODEX_HOME")]), broad: &[RunsProjectCode]),
    row!(Agents, "gemini", own_logins: l::GEMINI, uses_logins: &["gcloud"], outside_store: OutsideStore::Possible, env: env!(carrying: &[N("GEMINI_API_KEY"), N("GOOGLE_API_KEY"), N("GOOGLE_GENAI_USE_VERTEXAI"), N("GOOGLE_GEMINI_BASE_URL"), N("GEMINI_FORCE_FILE_STORAGE")], pointing: &[path("GEMINI_CLI_HOME")], inherits: &[e::GCLOUD]), broad: &[RunsProjectCode]),
    row!(Agents, "opencode" { sign_in: &[Seq(&["auth", "login"]), Seq(&["providers", "login"])] }, own_logins: l::OPENCODE, uses_logins: PROVIDER_LOGINS, env: env!(carrying: &[N("OPENCODE_API_KEY"), N("ANTHROPIC_API_KEY"), N("ANTHROPIC_AUTH_TOKEN"), N("OPENAI_API_KEY"), N("GEMINI_API_KEY"), N("GOOGLE_API_KEY"), N("OPENROUTER_API_KEY"), N("OPENCODE_CONFIG_CONTENT")], pointing: &[path("OPENCODE_CONFIG"), path("OPENCODE_CONFIG_DIR")], inherits: &[e::AWS, e::GCLOUD, e::AZURE]), broad: &[RunsProjectCode]),
];
