use super::super::{Location, LocationBase, ServicePlace};
use super::logins::{absolute, env_path, home};
use ServicePlace::{Key, KeyInChildren, Socket, SocketDirectory as Directory, SocketInChildren};

const fn endpoint(name: &'static str) -> Location {
    Location {
        base: LocationBase::UnixEndpoint(name),
        path: "",
    }
}

pub(super) const DOCKER: &[ServicePlace] = &[
    Socket(absolute("/var/run/docker.sock")),
    Socket(home(".docker/run/docker.sock")),
    Directory(home(".docker/run")),
    Socket(home(".docker/desktop/docker.sock")),
    Directory(home(".docker/desktop")),
    Socket(env_path("XDG_RUNTIME_DIR", "docker.sock")),
    Socket(endpoint("DOCKER_HOST")),
    // Both desktops publish Docker-compatible endpoints.
    Socket(home(".rd/docker.sock")),
    Socket(home(".orbstack/run/docker.sock")),
];
pub(super) const CONTAINERD: &[ServicePlace] = &[
    Socket(absolute("/run/containerd/containerd.sock")),
    Socket(absolute("/var/run/containerd/containerd.sock")),
    Directory(env_path("XDG_RUNTIME_DIR", "containerd")),
    Directory(env_path("XDG_RUNTIME_DIR", "containerd-rootless")),
];
pub(super) const PODMAN: &[ServicePlace] = &[
    Socket(absolute("/run/podman/podman.sock")),
    Socket(absolute("/var/run/podman/podman.sock")),
    Socket(env_path("XDG_RUNTIME_DIR", "podman/podman.sock")),
    Directory(env_path("XDG_RUNTIME_DIR", "podman")),
    Socket(home(".local/share/containers/podman/machine/podman.sock")),
    Directory(home(".local/share/containers/podman/machine")),
    Socket(endpoint("CONTAINER_HOST")),
];
pub(super) const LIMA: &[ServicePlace] = &[
    Key(home(".lima/_config")),
    Key(env_path("LIMA_HOME", "_config")),
    SocketInChildren {
        parent: home(".lima"),
        file: "ha.sock",
    },
    SocketInChildren {
        parent: home(".lima"),
        file: "sock/docker.sock",
    },
    SocketInChildren {
        parent: home(".lima"),
        file: "sock/containerd.sock",
    },
    SocketInChildren {
        parent: env_path("LIMA_HOME", ""),
        file: "ha.sock",
    },
    SocketInChildren {
        parent: env_path("LIMA_HOME", ""),
        file: "sock/docker.sock",
    },
    SocketInChildren {
        parent: env_path("LIMA_HOME", ""),
        file: "sock/containerd.sock",
    },
];
pub(super) const COLIMA: &[ServicePlace] = &[
    Socket(home(".colima/docker.sock")),
    SocketInChildren {
        parent: home(".colima"),
        file: "docker.sock",
    },
    SocketInChildren {
        parent: home(".colima"),
        file: "containerd.sock",
    },
    KeyInChildren {
        parent: home(".colima"),
        file: "ssh_config",
    },
    SocketInChildren {
        parent: env_path("COLIMA_HOME", ""),
        file: "docker.sock",
    },
    SocketInChildren {
        parent: env_path("COLIMA_HOME", ""),
        file: "containerd.sock",
    },
    KeyInChildren {
        parent: env_path("COLIMA_HOME", ""),
        file: "ssh_config",
    },
];
pub(super) const ORBSTACK: &[ServicePlace] = &[
    Socket(home(".orbstack/run/docker.sock")),
    Socket(home(".orbstack/run/ssh.sock")),
    Key(home(".orbstack/ssh")),
];
pub(super) const PARALLELS: &[ServicePlace] = &[
    Socket(absolute("/var/run/parallels-dispatcher.socket")),
    Directory(absolute("/var/run/parallels")),
];
pub(super) const LIBVIRT: &[ServicePlace] = &[
    Directory(absolute("/run/libvirt")),
    Directory(absolute("/var/run/libvirt")),
    Directory(env_path("XDG_RUNTIME_DIR", "libvirt")),
];
pub(super) const MULTIPASS: &[ServicePlace] = &[
    Socket(absolute("/var/run/multipass_socket")),
    Socket(absolute("/var/snap/multipass/common/multipass_socket")),
];
