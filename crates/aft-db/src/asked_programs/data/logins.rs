use super::super::{Location, LocationBase, LoginPlace};

pub(super) const fn home(path: &'static str) -> Location {
    Location {
        base: LocationBase::Home,
        path,
    }
}

pub(super) const fn absolute(path: &'static str) -> Location {
    Location {
        base: LocationBase::Absolute,
        path,
    }
}

pub(super) const fn env_path(key: &'static str, path: &'static str) -> Location {
    Location {
        base: LocationBase::Env(key),
        path,
    }
}

const fn env_list(key: &'static str) -> Location {
    Location {
        base: LocationBase::EnvList(key),
        path: "",
    }
}

macro_rules! login {
    ($path:literal, $source:expr $(, $overrides:expr)* $(,)?) => {
        LoginPlace { default: home($path), overrides: &[$($overrides),*], source: $source }
    };
}

const XDG: &str = "XDG_CONFIG_HOME";
const DATA: &str = "XDG_DATA_HOME";
const HELM_DOCS: &str = "https://helm.sh/docs/helm/helm_registry_login/";

pub(super) const GH: &[LoginPlace] = &[login!(
    ".config/gh/hosts.yml",
    "https://cli.github.com/manual/gh_auth_login",
    env_path(XDG, "gh/hosts.yml"),
    env_path("GH_CONFIG_DIR", "hosts.yml")
)];
pub(super) const GLAB: &[LoginPlace] = &[
    login!(
        ".config/glab-cli/config.yml",
        "https://docs.gitlab.com/cli/auth/login/",
        env_path(XDG, "glab-cli/config.yml"),
        env_path("GLAB_CONFIG_DIR", "config.yml")
    ),
    login!(
        "Library/Application Support/glab-cli/config.yml",
        "https://docs.gitlab.com/cli/"
    ),
];
pub(super) const TEA: &[LoginPlace] = &[login!(
    ".config/tea/config.yml",
    "https://gitea.com/gitea/tea/src/branch/main/modules/config",
    env_path(XDG, "tea/config.yml")
)];

const AWS_DOCS: &str = "https://docs.aws.amazon.com/cli/latest/userguide/cli-configure-files.html";
pub(super) const AWS: &[LoginPlace] = &[
    login!(
        ".aws/credentials",
        AWS_DOCS,
        env_path("AWS_SHARED_CREDENTIALS_FILE", "")
    ),
    login!(".aws/config", AWS_DOCS, env_path("AWS_CONFIG_FILE", "")),
    login!(".aws/cli/cache", AWS_DOCS),
    login!(
        ".aws/sso/cache",
        "https://docs.aws.amazon.com/cli/latest/userguide/cli-configure-sso.html"
    ),
];
const GCLOUD_DOCS: &str = "https://cloud.google.com/sdk/gcloud/reference/topic/configurations";
pub(super) const GCLOUD: &[LoginPlace] = &[
    login!(
        ".config/gcloud/credentials.db",
        GCLOUD_DOCS,
        env_path("CLOUDSDK_CONFIG", "credentials.db")
    ),
    login!(
        ".config/gcloud/access_tokens.db",
        GCLOUD_DOCS,
        env_path("CLOUDSDK_CONFIG", "access_tokens.db")
    ),
    login!(
        ".config/gcloud/legacy_credentials",
        GCLOUD_DOCS,
        env_path("CLOUDSDK_CONFIG", "legacy_credentials")
    ),
    login!(
        ".config/gcloud/application_default_credentials.json",
        "https://cloud.google.com/docs/authentication/application-default-credentials",
        env_path("CLOUDSDK_CONFIG", "application_default_credentials.json"),
        env_path("GOOGLE_APPLICATION_CREDENTIALS", "")
    ),
];
pub(super) const GSUTIL: &[LoginPlace] = &[login!(
    ".boto",
    "https://cloud.google.com/storage/docs/boto-gsutil",
    env_path("BOTO_CONFIG", ""),
    env_list("BOTO_PATH")
)];
const AZ_IDENTITY: &str =
    "https://github.com/Azure/azure-cli/tree/dev/src/azure-cli-core/azure/cli/core/auth";
pub(super) const AZ: &[LoginPlace] = &[
    login!(
        ".azure/msal_token_cache.json",
        AZ_IDENTITY,
        env_path("AZURE_CONFIG_DIR", "msal_token_cache.json")
    ),
    login!(
        ".azure/msal_token_cache.bin",
        AZ_IDENTITY,
        env_path("AZURE_CONFIG_DIR", "msal_token_cache.bin")
    ),
    login!(
        ".azure/service_principal_entries.json",
        AZ_IDENTITY,
        env_path("AZURE_CONFIG_DIR", "service_principal_entries.json")
    ),
];
pub(super) const AZD: &[LoginPlace] = &[login!(
    ".azd/auth",
    "https://github.com/Azure/azure-dev/tree/main/cli/azd/pkg/auth",
    env_path("AZD_CONFIG_DIR", "auth")
)];
pub(super) const OCI: &[LoginPlace] = &[login!(
    ".oci/config",
    "https://docs.oracle.com/en-us/iaas/Content/API/Concepts/sdkconfig.htm",
    env_path("OCI_CLI_CONFIG_FILE", "")
)];
pub(super) const ALIYUN: &[LoginPlace] = &[login!(
    ".aliyun/config.json",
    "https://www.alibabacloud.com/help/en/cli/configure-credentials"
)];
const DOCTL_DOCS: &str = "https://docs.digitalocean.com/reference/doctl/reference/auth/init/";
pub(super) const DOCTL: &[LoginPlace] = &[
    login!(
        ".config/doctl/config.yaml",
        DOCTL_DOCS,
        env_path(XDG, "doctl/config.yaml")
    ),
    login!("Library/Application Support/doctl/config.yaml", DOCTL_DOCS),
];
pub(super) const HCLOUD: &[LoginPlace] = &[login!(
    ".config/hcloud/cli.toml",
    "https://github.com/hetznercloud/cli/blob/main/docs/configuration.md",
    env_path(XDG, "hcloud/cli.toml"),
    env_path("HCLOUD_CONFIG", "")
)];
pub(super) const LINODE: &[LoginPlace] = &[login!(
    ".config/linode-cli",
    "https://github.com/linode/linode-cli",
    env_path(XDG, "linode-cli"),
    env_path("LINODE_CLI_CONFIG", "")
)];
pub(super) const SCW: &[LoginPlace] = &[login!(
    ".config/scw/config.yaml",
    "https://github.com/scaleway/scaleway-cli/blob/main/docs/commands/config.md",
    env_path(XDG, "scw/config.yaml"),
    env_path("SCW_CONFIG_PATH", "")
)];
pub(super) const CIVO: &[LoginPlace] = &[login!(".civo.json", "https://github.com/civo/cli")];
pub(super) const IBM: &[LoginPlace] = &[login!(
    ".bluemix/config.json",
    "https://cloud.ibm.com/docs/cli?topic=cli-ibmcloud_env_var",
    env_path("IBMCLOUD_HOME", ".bluemix/config.json")
)];
pub(super) const VULTR: &[LoginPlace] = &[login!(
    ".vultr-cli.yaml",
    "https://github.com/vultr/vultr-cli",
    env_path("VULTR_CONFIG", "")
)];

pub(super) const KUBE: &[LoginPlace] = &[login!(
    ".kube/config",
    "https://kubernetes.io/docs/concepts/configuration/organize-cluster-access-kubeconfig/",
    env_list("KUBECONFIG")
)];
pub(super) const HELM: &[LoginPlace] = &[
    login!(
        ".config/helm/registry/config.json",
        HELM_DOCS,
        env_path(XDG, "helm/registry/config.json"),
        env_path("HELM_CONFIG_HOME", "registry/config.json"),
        env_path("HELM_REGISTRY_CONFIG", "")
    ),
    login!(
        "Library/Preferences/helm/registry/config.json",
        "https://helm.sh/docs/helm/helm/"
    ),
];
pub(super) const ARGOCD: &[LoginPlace] = &[login!(
    ".config/argocd/config",
    "https://argo-cd.readthedocs.io/en/stable/user-guide/commands/argocd/",
    env_path(XDG, "argocd/config"),
    env_path("ARGOCD_CONFIG_DIR", "config")
)];
const TF_DOCS: &str = "https://developer.hashicorp.com/terraform/cli/config/config-file";
pub(super) const TERRAFORM: &[LoginPlace] = &[
    login!(
        ".terraform.d/credentials.tfrc.json",
        "https://developer.hashicorp.com/terraform/cli/commands/login"
    ),
    login!(".terraformrc", TF_DOCS, env_path("TF_CLI_CONFIG_FILE", "")),
];
const TOFU_DOCS: &str = "https://opentofu.org/docs/cli/config/config-file/";
pub(super) const TOFU: &[LoginPlace] = &[
    login!(".terraform.d/credentials.tfrc.json", TOFU_DOCS),
    login!(".tofurc", TOFU_DOCS, env_path("TF_CLI_CONFIG_FILE", "")),
];
pub(super) const PULUMI: &[LoginPlace] = &[login!(
    ".pulumi/credentials.json",
    "https://www.pulumi.com/docs/iac/cli/commands/pulumi_login/",
    env_path("PULUMI_HOME", "credentials.json")
)];
pub(super) const DATABRICKS: &[LoginPlace] = &[
    login!(
        ".databrickscfg",
        "https://docs.databricks.com/aws/en/dev-tools/auth/config-profiles",
        env_path("DATABRICKS_CONFIG_FILE", "")
    ),
    login!(
        ".databricks/token-cache.json",
        "https://docs.databricks.com/aws/en/dev-tools/cli/authentication#token-storage"
    ),
];
const SNOW_DOCS: &str =
    "https://docs.snowflake.com/en/developer-guide/snowflake-cli/connecting/configure-cli";
pub(super) const SNOW: &[LoginPlace] = &[
    login!(
        ".snowflake/config.toml",
        SNOW_DOCS,
        env_path("SNOWFLAKE_HOME", "config.toml")
    ),
    login!(
        ".snowflake/connections.toml",
        SNOW_DOCS,
        env_path("SNOWFLAKE_HOME", "connections.toml")
    ),
    login!(
        ".config/snowflake/config.toml",
        SNOW_DOCS,
        env_path(XDG, "snowflake/config.toml")
    ),
    login!(
        ".config/snowflake/connections.toml",
        SNOW_DOCS,
        env_path(XDG, "snowflake/connections.toml")
    ),
    login!(
        "Library/Application Support/snowflake/config.toml",
        SNOW_DOCS
    ),
    login!(
        "Library/Application Support/snowflake/connections.toml",
        SNOW_DOCS
    ),
];
pub(super) const SNOWSQL: &[LoginPlace] = &[login!(
    ".snowsql/config",
    "https://docs.snowflake.com/en/user-guide/snowsql-config"
)];

const VERCEL_DOCS: &str = "https://vercel.com/docs/project-configuration/global-configuration";
const VERCEL_PATHS: &str =
    "https://github.com/vercel/vercel/blob/main/packages/cli-config/src/paths.ts";
pub(super) const VERCEL: &[LoginPlace] = &[
    login!(
        ".local/share/com.vercel.cli/auth.json",
        VERCEL_DOCS,
        env_path(DATA, "com.vercel.cli/auth.json")
    ),
    login!(
        "Library/Application Support/com.vercel.cli/auth.json",
        VERCEL_DOCS
    ),
    login!(".now/auth.json", VERCEL_PATHS),
    login!(
        ".local/share/now/auth.json",
        VERCEL_PATHS,
        env_path(DATA, "now/auth.json")
    ),
    login!("Library/Application Support/now/auth.json", VERCEL_PATHS),
];
pub(super) const WRANGLER: &[LoginPlace] = &[
    login!(
        ".config/.wrangler/config/default.toml",
        "https://github.com/cloudflare/workers-sdk/tree/main/packages/wrangler/src/user",
        env_path(XDG, ".wrangler/config/default.toml")
    ),
    login!(
        ".wrangler/config/default.toml",
        "https://github.com/cloudflare/workers-sdk/tree/main/packages/wrangler/src/user"
    ),
];
const NETLIFY_DOCS: &str =
    "https://docs.netlify.com/api-and-cli-guides/cli-guides/get-started-with-cli/";
pub(super) const NETLIFY: &[LoginPlace] = &[
    login!(
        ".config/netlify/config.json",
        NETLIFY_DOCS,
        env_path(XDG, "netlify/config.json")
    ),
    login!("Library/Preferences/netlify/config.json", NETLIFY_DOCS),
];
pub(super) const FLY: &[LoginPlace] = &[login!(
    ".fly/config.yml",
    "https://github.com/superfly/flyctl/tree/master/internal/config",
    env_path("FLY_CONFIG_DIR", "config.yml")
)];
pub(super) const RAILWAY: &[LoginPlace] = &[login!(
    ".railway/config.json",
    "https://github.com/railwayapp/cli/blob/master/src/config.rs"
)];
pub(super) const HEROKU: &[LoginPlace] = &[login!(
    ".netrc",
    "https://devcenter.heroku.com/articles/authentication",
    env_path("NETRC", "")
)];
pub(super) const FIREBASE: &[LoginPlace] = &[login!(
    ".config/configstore/firebase-tools.json",
    "https://github.com/firebase/firebase-tools/blob/master/src/configstore.ts",
    env_path(XDG, "configstore/firebase-tools.json")
)];
pub(super) const SUPABASE: &[LoginPlace] = &[login!(
    ".supabase/access-token",
    "https://supabase.com/docs/reference/cli/supabase-login",
    env_path("SUPABASE_HOME", "access-token")
)];
pub(super) const RENDER: &[LoginPlace] = &[login!(
    ".render/cli.yaml",
    "https://github.com/render-oss/cli/blob/main/pkg/config/config.go",
    env_path("RENDER_CLI_CONFIG_PATH", ""),
    env_path("RENDER_CLI_CONFIG_DIR", "cli.yaml")
)];
pub(super) const EAS: &[LoginPlace] = &[login!(
    ".expo/state.json",
    "https://github.com/expo/expo-cli/blob/main/packages/xdl/src/UserSettings.ts",
    env_path("EXPO_HOME", "state.json")
)];
pub(super) const SHOPIFY: &[LoginPlace] = &[login!(
    ".config/shopify-cli-kit-nodejs/config.json",
    "https://github.com/Shopify/cli/tree/main/packages/cli-kit/src/private/node/session",
    env_path(XDG, "shopify-cli-kit-nodejs/config.json")
)];
pub(super) const STRIPE: &[LoginPlace] = &[login!(
    ".config/stripe/config.toml",
    "https://docs.stripe.com/stripe-cli/use-cli",
    env_path(XDG, "stripe/config.toml")
)];
pub(super) const TWILIO: &[LoginPlace] = &[login!(
    ".twilio-cli/config.json",
    "https://github.com/twilio/twilio-cli-core/tree/main/src/services/config"
)];
pub(super) const SENTRY: &[LoginPlace] = &[login!(
    ".sentryclirc",
    "https://docs.sentry.io/cli/configuration/"
)];
pub(super) const MODAL: &[LoginPlace] = &[login!(
    ".modal.toml",
    "https://modal.com/docs/reference/cli/token",
    env_path("MODAL_CONFIG_PATH", "")
)];
pub(super) const HF: &[LoginPlace] = &[
    login!(
        ".cache/huggingface/token",
        "https://huggingface.co/docs/huggingface_hub/package_reference/environment_variables",
        env_path("XDG_CACHE_HOME", "huggingface/token"),
        env_path("HF_HOME", "token"),
        env_path("HF_TOKEN_PATH", "")
    ),
    login!(
        ".cache/huggingface/stored_tokens",
        "https://huggingface.co/docs/huggingface_hub/guides/cli",
        env_path("XDG_CACHE_HOME", "huggingface/stored_tokens"),
        env_path("HF_HOME", "stored_tokens")
    ),
];
pub(super) const KAGGLE: &[LoginPlace] = &[
    login!(
        ".kaggle/kaggle.json",
        "https://github.com/Kaggle/kaggle-api",
        env_path("KAGGLE_CONFIG_DIR", "kaggle.json")
    ),
    login!(
        ".kaggle/access_token",
        "https://github.com/Kaggle/kaggle-api",
        env_path("KAGGLE_CONFIG_DIR", "access_token")
    ),
];
pub(super) const WANDB: &[LoginPlace] = &[login!(
    ".netrc",
    "https://docs.wandb.ai/models/ref/cli/wandb-login",
    env_path("NETRC", "")
)];
pub(super) const NEON: &[LoginPlace] = &[login!(
    ".config/neonctl/credentials.json",
    "https://neon.com/docs/reference/cli-auth",
    env_path(XDG, "neonctl/credentials.json")
)];
const TURSO_DOCS: &str = "https://github.com/tursodatabase/turso-cli#settings";
pub(super) const TURSO: &[LoginPlace] = &[
    login!(
        ".config/turso/settings.json",
        TURSO_DOCS,
        env_path(XDG, "turso/settings.json")
    ),
    login!(
        "Library/Application Support/turso/settings.json",
        TURSO_DOCS
    ),
];
pub(super) const CLOUDFLARED: &[LoginPlace] = &[
    login!(".cloudflared/cert.pem", "https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/do-more-with-tunnels/local-management/tunnel-permissions/", env_path("TUNNEL_ORIGIN_CERT", ""), env_path("TUNNEL_CRED_FILE", "")),
];
const NGROK_DOCS: &str = "https://ngrok.com/docs/agent/config";
pub(super) const NGROK: &[LoginPlace] = &[
    login!(
        ".config/ngrok/ngrok.yml",
        NGROK_DOCS,
        env_path(XDG, "ngrok/ngrok.yml")
    ),
    login!("Library/Application Support/ngrok/ngrok.yml", NGROK_DOCS),
    login!(
        ".ngrok2/ngrok.yml",
        "https://ngrok.com/docs/agent/upgrade-v2-v3"
    ),
];
pub(super) const RCLONE: &[LoginPlace] = &[
    login!(
        ".config/rclone/rclone.conf",
        "https://rclone.org/docs/#config-string",
        env_path(XDG, "rclone/rclone.conf"),
        env_path("RCLONE_CONFIG", "")
    ),
    login!(".rclone.conf", "https://rclone.org/docs/#config-string"),
];

pub(super) const OP: &[LoginPlace] = &[login!(
    ".config/op/config",
    "https://developer.1password.com/docs/cli/reference/",
    env_path("OP_CONFIG_DIR", "config")
)];
pub(super) const BW: &[LoginPlace] = &[
    login!(
        ".config/Bitwarden CLI/data.json",
        "https://bitwarden.com/help/cli/#configuration",
        env_path(XDG, "Bitwarden CLI/data.json"),
        env_path("BITWARDENCLI_APPDATA_DIR", "data.json")
    ),
    login!(
        "Library/Application Support/Bitwarden CLI/data.json",
        "https://bitwarden.com/help/cli/#configuration"
    ),
];
pub(super) const VAULT: &[LoginPlace] = &[login!(
    ".vault-token",
    "https://developer.hashicorp.com/vault/docs/commands/token-helper"
)];
pub(super) const BAO: &[LoginPlace] = &[login!(
    ".bao-token",
    "https://openbao.org/docs/commands/token-helper/"
)];
pub(super) const PASS: &[LoginPlace] = &[
    login!(
        ".password-store",
        "https://www.passwordstore.org/",
        env_path("PASSWORD_STORE_DIR", "")
    ),
    login!(
        ".gnupg",
        "https://www.gnupg.org/documentation/manuals/gnupg/GPG-Configuration.html",
        env_path("GNUPGHOME", "")
    ),
];
pub(super) const GOPASS: &[LoginPlace] = &[login!(
    ".local/share/gopass/stores/root",
    "https://github.com/gopasspw/gopass/blob/master/docs/setup.md",
    env_path(DATA, "gopass/stores/root")
)];
pub(super) const DOPPLER: &[LoginPlace] = &[login!(
    ".doppler/.doppler.yaml",
    "https://github.com/DopplerHQ/cli/tree/master/pkg/config",
    env_path("DOPPLER_CONFIG_DIR", ".doppler.yaml")
)];
pub(super) const INFISICAL: &[LoginPlace] = &[login!(
    ".infisical/infisical-config.json",
    "https://infisical.com/docs/cli/commands/login"
)];
pub(super) const SOPS: &[LoginPlace] = &[
    login!(
        ".config/sops/age/keys.txt",
        "https://github.com/getsops/sops#encrypting-using-age",
        env_path(XDG, "sops/age/keys.txt"),
        env_path("SOPS_AGE_KEY_FILE", "")
    ),
    login!(
        "Library/Application Support/sops/age/keys.txt",
        "https://github.com/getsops/sops#encrypting-using-age"
    ),
];

pub(super) const NPM: &[LoginPlace] = &[login!(
    ".npmrc",
    "https://docs.npmjs.com/cli/v11/configuring-npm/npmrc",
    env_path("NPM_CONFIG_USERCONFIG", ""),
    env_path("npm_config_userconfig", ""),
    env_path("NPM_CONFIG_GLOBALCONFIG", ""),
    env_path("npm_config_globalconfig", "")
)];
pub(super) const PNPM: &[LoginPlace] = &[
    login!(
        ".config/pnpm/auth.ini",
        "https://pnpm.io/npmrc",
        env_path(XDG, "pnpm/auth.ini")
    ),
    login!("Library/Preferences/pnpm/auth.ini", "https://pnpm.io/npmrc"),
];
pub(super) const YARN: &[LoginPlace] =
    &[login!(".yarnrc.yml", "https://yarnpkg.com/cli/npm/login")];
const CARGO_DOCS: &str = "https://doc.rust-lang.org/cargo/reference/config.html#credentials";
pub(super) const CARGO: &[LoginPlace] = &[
    login!(
        ".cargo/credentials.toml",
        CARGO_DOCS,
        env_path("CARGO_HOME", "credentials.toml")
    ),
    login!(
        ".cargo/credentials",
        CARGO_DOCS,
        env_path("CARGO_HOME", "credentials")
    ),
];
pub(super) const UV: &[LoginPlace] = &[login!(
    ".local/share/uv/credentials/credentials.toml",
    "https://docs.astral.sh/uv/concepts/authentication/http/",
    env_path(DATA, "uv/credentials/credentials.toml")
)];
const POETRY_DOCS: &str = "https://python-poetry.org/docs/repositories/#configuring-credentials";
pub(super) const POETRY: &[LoginPlace] = &[
    login!(
        ".config/pypoetry/auth.toml",
        POETRY_DOCS,
        env_path(XDG, "pypoetry/auth.toml"),
        env_path("POETRY_CONFIG_DIR", "auth.toml")
    ),
    login!(
        "Library/Application Support/pypoetry/auth.toml",
        POETRY_DOCS
    ),
];
pub(super) const TWINE: &[LoginPlace] = &[login!(
    ".pypirc",
    "https://packaging.python.org/en/latest/specifications/pypirc/"
)];
pub(super) const GEM: &[LoginPlace] = &[
    login!(
        ".gem/credentials",
        "https://guides.rubygems.org/command-reference/#gem-push"
    ),
    login!(
        ".local/share/gem/credentials",
        "https://guides.rubygems.org/command-reference/#gem-push",
        env_path(DATA, "gem/credentials")
    ),
];
pub(super) const JF: &[LoginPlace] = &[login!(
    ".jfrog/jfrog-cli.conf.v6",
    "https://docs.jfrog.com/integrations/docs/jfrog-cli-environment-variables",
    env_path("JFROG_CLI_HOME_DIR", "jfrog-cli.conf.v6")
)];

pub(super) const DOCKER: &[LoginPlace] = &[login!(
    ".docker/config.json",
    "https://docs.docker.com/reference/cli/docker/login/",
    env_path("DOCKER_CONFIG", "config.json")
)];
pub(super) const PODMAN: &[LoginPlace] = &[login!(
    ".config/containers/auth.json",
    "https://docs.podman.io/en/latest/markdown/podman-login.1.html",
    env_path(XDG, "containers/auth.json"),
    env_path("XDG_RUNTIME_DIR", "containers/auth.json"),
    env_path("REGISTRY_AUTH_FILE", "")
)];
pub(super) const FASTLANE: &[LoginPlace] = &[login!(
    ".fastlane/spaceship",
    "https://docs.fastlane.tools/getting-started/ios/authentication/"
)];
pub(super) const CLAUDE: &[LoginPlace] = &[login!(
    ".claude/.credentials.json",
    "https://code.claude.com/docs/en/settings",
    env_path("CLAUDE_CONFIG_DIR", ".credentials.json")
)];
pub(super) const CODEX: &[LoginPlace] = &[login!(
    ".codex/auth.json",
    "https://developers.openai.com/codex/auth#login-caching",
    env_path("CODEX_HOME", "auth.json")
)];
pub(super) const GEMINI: &[LoginPlace] = &[
    login!(".gemini/oauth_creds.json", "https://github.com/google-gemini/gemini-cli/blob/main/packages/core/src/config/storage.ts", env_path("GEMINI_CLI_HOME", ".gemini/oauth_creds.json")),
    login!(".gemini/gemini-credentials.json", "https://github.com/google-gemini/gemini-cli/blob/main/packages/core/src/services/fileKeychain.ts", env_path("GEMINI_CLI_HOME", ".gemini/gemini-credentials.json")),
    login!(".gemini/mcp-oauth-tokens.json", "https://github.com/google-gemini/gemini-cli/blob/main/packages/cli/src/utils/sandboxUtils.ts", env_path("GEMINI_CLI_HOME", ".gemini/mcp-oauth-tokens.json")),
    login!(".gemini/a2a-oauth-tokens.json", "https://github.com/google-gemini/gemini-cli/blob/main/packages/cli/src/utils/sandboxUtils.ts", env_path("GEMINI_CLI_HOME", ".gemini/a2a-oauth-tokens.json")),
];
pub(super) const OPENCODE: &[LoginPlace] = &[login!(
    ".local/share/opencode/auth.json",
    "https://github.com/anomalyco/opencode/blob/dev/packages/opencode/src/auth/index.ts",
    env_path(DATA, "opencode/auth.json")
)];
