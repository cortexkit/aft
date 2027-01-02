use super::super::{EnvName, EnvRules, PointingKind, PointingName};
use EnvName::{Exact as N, Prefix as P};

const fn path(name: &'static str) -> PointingName {
    PointingName {
        name,
        kind: PointingKind::Path,
    }
}

const fn endpoint(name: &'static str) -> PointingName {
    PointingName {
        name,
        kind: PointingKind::Endpoint,
    }
}

macro_rules! env {
    ($($field:ident: $value:expr),* $(,)?) => {
        EnvRules { $($field: $value,)* ..EnvRules::NONE }
    };
}
pub(super) use env;

pub(super) const GH: EnvRules = env!(
    carrying: &[N("GH_TOKEN"), N("GITHUB_TOKEN"), N("GH_ENTERPRISE_TOKEN"), N("GITHUB_ENTERPRISE_TOKEN")],
    pointing: &[path("GH_CONFIG_DIR")],
    choosing: &["GH_HOST", "GH_REPO"],
);
pub(super) const GLAB: EnvRules = env!(
    carrying: &[N("GITLAB_TOKEN"), N("GITLAB_ACCESS_TOKEN"), N("OAUTH_TOKEN"), N("GLAB_TOKEN"), N("GITLAB_API_HOST"), N("GITLAB_API_PROTOCOL")],
    pointing: &[path("GLAB_CONFIG_DIR")], choosing: &["GITLAB_HOST"],
);
pub(super) const AWS: EnvRules = env!(
    carrying: &[
        N("AWS_ACCESS_KEY_ID"), N("AWS_SECRET_ACCESS_KEY"), N("AWS_SESSION_TOKEN"), N("AWS_SECURITY_TOKEN"),
        N("AWS_WEB_IDENTITY_TOKEN_FILE"), N("AWS_ROLE_ARN"), N("AWS_ROLE_SESSION_NAME"), N("AWS_CONTAINER_AUTHORIZATION_TOKEN"),
        N("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE"), N("AWS_CONTAINER_CREDENTIALS_FULL_URI"), N("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI"),
        N("AWS_CREDENTIAL_EXPIRATION"), N("AWS_LOGIN_CACHE_DIRECTORY"), N("AWS_CA_BUNDLE"), N("AWS_ACCOUNT_ID"),
        N("AWS_ACCOUNT_ID_ENDPOINT_MODE"), P("AWS_ENDPOINT_URL"),
    ],
    pointing: &[path("AWS_CONFIG_FILE"), path("AWS_SHARED_CREDENTIALS_FILE")],
    choosing: &["AWS_PROFILE", "AWS_DEFAULT_PROFILE", "AWS_REGION", "AWS_DEFAULT_REGION"],
);
pub(super) const GCLOUD: EnvRules = env!(
    carrying: &[
        N("CLOUDSDK_AUTH_ACCESS_TOKEN"), N("CLOUDSDK_AUTH_ACCESS_TOKEN_FILE"), N("CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE"),
        N("CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT"), N("GOOGLE_OAUTH_ACCESS_TOKEN"), P("CLOUDSDK_API_ENDPOINT_OVERRIDES_"),
    ],
    pointing: &[path("CLOUDSDK_CONFIG"), path("GOOGLE_APPLICATION_CREDENTIALS")],
    choosing: &["CLOUDSDK_ACTIVE_CONFIG_NAME", "CLOUDSDK_CORE_ACCOUNT", "CLOUDSDK_CORE_PROJECT", "CLOUDSDK_COMPUTE_REGION", "CLOUDSDK_COMPUTE_ZONE", "GOOGLE_CLOUD_PROJECT"],
);
pub(super) const AZURE: EnvRules = env!(
    carrying: &[
        N("AZURE_CLIENT_SECRET"), N("AZURE_CLIENT_CERTIFICATE_PATH"), N("AZURE_CLIENT_CERTIFICATE_PASSWORD"),
        N("AZURE_FEDERATED_TOKEN_FILE"), N("AZURE_USERNAME"), N("AZURE_PASSWORD"), N("AZURE_STORAGE_KEY"),
        N("AZURE_STORAGE_CONNECTION_STRING"), N("AZURE_STORAGE_SAS_TOKEN"), N("AZURE_AUTHORITY_HOST"),
    ],
    pointing: &[path("AZURE_CONFIG_DIR")],
    choosing: &["AZURE_TENANT_ID", "AZURE_SUBSCRIPTION_ID", "AZURE_CLIENT_ID", "AZURE_DEFAULTS_GROUP", "AZURE_DEFAULTS_LOCATION"],
);
pub(super) const TF: EnvRules = env!(
    carrying: &[
        P("TF_VAR_"), P("TF_TOKEN_"), P("TF_CLI_ARGS"), N("TF_PLUGIN_CACHE_DIR"), N("TF_DATA_DIR"),
        N("GOOGLE_CREDENTIALS"), N("GOOGLE_IMPERSONATE_SERVICE_ACCOUNT"), N("ARM_CLIENT_SECRET"),
        N("ARM_CLIENT_CERTIFICATE_PATH"), N("ARM_CLIENT_CERTIFICATE_PASSWORD"), N("ARM_ACCESS_KEY"),
        N("ARM_SAS_TOKEN"), N("ARM_OIDC_TOKEN"), N("ARM_OIDC_TOKEN_FILE_PATH"),
    ],
    pointing: &[path("TF_CLI_CONFIG_FILE")],
    choosing: &["TF_WORKSPACE", "ARM_SUBSCRIPTION_ID", "ARM_TENANT_ID", "ARM_CLIENT_ID"],
    inherits: &[AWS, GCLOUD, AZURE],
);
pub(super) const KUBE: EnvRules = env!(
    pointing: &[PointingName { name: "KUBECONFIG", kind: PointingKind::PathList }],
);
pub(super) const DOCKER: EnvRules = env!(
    carrying: &[N("DOCKER_AUTH_CONFIG"), N("DOCKER_TLS"), N("DOCKER_TLS_VERIFY"), N("DOCKER_API_VERSION")],
    pointing: &[endpoint("DOCKER_HOST"), path("DOCKER_CONFIG"), path("DOCKER_CERT_PATH")],
    choosing: &["DOCKER_CONTEXT", "DOCKER_DEFAULT_PLATFORM"],
);
pub(super) const PODMAN: EnvRules = env!(
    carrying: &[N("CONTAINERS_CONF"), N("CONTAINERS_STORAGE_CONF"), N("PODMAN_CONNECTIONS_CONF")],
    pointing: &[endpoint("CONTAINER_HOST"), path("REGISTRY_AUTH_FILE"), path("CONTAINER_SSHKEY")],
    choosing: &["CONTAINER_CONNECTION"],
);
pub(super) const BUILDAH: EnvRules = env!(
    pointing: &[path("REGISTRY_AUTH_FILE")],
    choosing: &["BUILDAH_ISOLATION", "STORAGE_DRIVER"],
);
pub(super) const NODE: EnvRules = env!(
    carrying: &[
        N("NPM_TOKEN"), N("NODE_AUTH_TOKEN"), N("NPM_AUTH_TOKEN"), N("BUN_AUTH_TOKEN"),
        N("YARN_NPM_AUTH_TOKEN"), N("YARN_NPM_AUTH_IDENT"), N("NPM_CONFIG_REGISTRY"), N("npm_config_registry"),
        N("NPM_CONFIG_OTP"), N("npm_config_otp"), N("NPM_CONFIG_TAG"), N("npm_config_tag"),
    ],
    pointing: &[path("NPM_CONFIG_USERCONFIG"), path("npm_config_userconfig"), path("NPM_CONFIG_GLOBALCONFIG"), path("npm_config_globalconfig")],
);
pub(super) const CARGO: EnvRules = env!(
    carrying: &[N("CARGO_REGISTRY_TOKEN"), P("CARGO_REGISTRIES_")],
    pointing: &[path("CARGO_HOME")],
);
pub(super) const SOPS: EnvRules = env!(
    carrying: &[
        N("SOPS_AGE_KEY"), N("SOPS_AGE_RECIPIENTS"), N("SOPS_AGE_KEY_CMD"), N("SOPS_PGP_FP"),
        N("SOPS_KMS_ARN"), N("SOPS_GCP_KMS_IDS"), N("SOPS_AZURE_KEYVAULT_URLS"), N("SOPS_VAULT_TOKEN"),
        N("SOPS_GPG_EXEC"),
    ],
    pointing: &[path("SOPS_AGE_KEY_FILE"), path("GNUPGHOME"), path("SOPS_CONFIG")],
    inherits: &[AWS, GCLOUD, AZURE],
);
