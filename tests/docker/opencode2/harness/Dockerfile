ARG AFT_GIT_SHA
ARG OPENCODE2_VERSION
ARG OPENCODE1_VERSION
# Where the harness binary comes from: compile it here (the default, so a
# checkout alone is enough to run the matrix), or take the same-SHA artifact
# the caller staged into the build context. The policy admits both as
# provenance sources; the artifact path exists so CI does not pay a second
# release build of a binary it has already produced.
ARG AFT_BINARY_SOURCE=checkout-build

FROM --platform=linux/amd64 mirror.gcr.io/library/rust:1-bookworm AS aft-checkout-build
ARG AFT_GIT_SHA
ARG CARGO_PROFILE=release
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/
COPY benchmarks/aft-search/engine-fixtures/*.json benchmarks/aft-search/engine-fixtures/
# The two ignored-entry fixtures set AFT_TEST_GREP_IGNORE_PROBE=ready so their
# directory comparison finishes before the reply instead of racing the worker.
RUN test -n "$AFT_GIT_SHA" && cargo build --locked --profile "$CARGO_PROFILE" -p agent-file-tools --features test-hooks
RUN mkdir -p /out && cp "/build/target/$CARGO_PROFILE/aft" /out/aft.real && \
    printf '%s\n' \
      '#!/bin/sh' \
      'if [ "${1:-}" = "--version" ] || [ "${1:-}" = "-V" ]; then' \
      "  /opt/aft/bin/aft.real \"\$@\" | sed 's/\$/ ($AFT_GIT_SHA)/'" \
      '  exit ${PIPESTATUS:-0}' \
      'fi' \
      'exec /opt/aft/bin/aft.real "$@"' > /out/aft && \
    chmod +x /out/aft /out/aft.real && \
    SHA256="$(sha256sum /out/aft | cut -d ' ' -f 1)" && \
    printf '{"git_sha":"%s","build_profile":"%s","sha256":"%s","source":"checkout-build"}\n' \
      "$AFT_GIT_SHA" "$CARGO_PROFILE" "$SHA256" > /out/build-info.json

# The caller stages the artifact directory (aft, aft.real, build-info.json)
# into the context under this name. Its build-info.json is the producer's,
# carrying source "same-sha-artifact"; nothing here writes or edits it.
FROM --platform=linux/amd64 mirror.gcr.io/library/node:24-bookworm-slim AS aft-prebuilt
COPY .aft-opencode2-artifact/ /out/
RUN test -f /out/aft && test -f /out/aft.real && test -f /out/build-info.json && \
    chmod +x /out/aft /out/aft.real

FROM aft-${AFT_BINARY_SOURCE} AS aft-builder

FROM --platform=linux/amd64 mirror.gcr.io/library/node:24-bookworm AS plugin-builder
WORKDIR /src
RUN curl -fsSL https://bun.sh/install | bash
ENV PATH="/root/.bun/bin:$PATH"
COPY . .
RUN bun install --frozen-lockfile && \
    bun run --cwd packages/aft-bridge build && \
    bun run --cwd packages/opencode-plugin build && \
    bun build packages/opencode-plugin/src/shared/rpc-client.ts --target bun --format esm --outfile /status-rpc-client.js && \
    mkdir -p /packs /plugin/node_modules/@cortexkit/aft-opencode /plugin/node_modules && \
    npm pack ./packages/opencode-plugin --pack-destination /packs >/dev/null && \
    tar -xzf /packs/*.tgz -C /plugin/node_modules/@cortexkit/aft-opencode --strip-components=1 && \
    if ! effect_package_json="$(node -p "require.resolve('effect/package.json', {paths:['/src/packages/opencode-plugin']})" 2>/dev/null)" || [ ! -f "$effect_package_json" ]; then \
      printf 'could not resolve effect/package.json from /src/packages/opencode-plugin\n' >&2; \
      exit 1; \
    fi && \
    effect_dir="$(dirname "$effect_package_json")" && \
    cp -a "$effect_dir" /plugin/node_modules/effect

FROM --platform=linux/amd64 mirror.gcr.io/library/node:24-bookworm-slim AS runtime
ARG OPENCODE2_VERSION
ARG OPENCODE1_VERSION
# bun goes to /usr/local, not /root/.bun: tests/docker/run-opencode2-test.sh
# starts this image as the invoking user's uid/gid so that the artifacts it
# writes into the mounted run root stay readable outside the container, and
# /root is mode 0700, so an interpreter installed there is unreachable for every
# user but root. HOME needs the same treatment: a uid with no passwd entry
# otherwise lands on HOME=/, which is not writable, and both bun and git write
# under HOME.
RUN test -n "$OPENCODE2_VERSION" && test -n "$OPENCODE1_VERSION" && \
    apt-get update && apt-get install -y --no-install-recommends ca-certificates curl git procps unzip && \
    rm -rf /var/lib/apt/lists/* && \
    curl -fsSL https://bun.sh/install | BUN_INSTALL=/usr/local bash && \
    npm install --prefix /opt/opencode --no-audit --no-fund \
      "@copilotkit/aimock@1.24.0" \
      "@opencode/cli@$OPENCODE2_VERSION" \
      "@opencode/cli-linux-x64@$OPENCODE2_VERSION" && \
    npm install --prefix /opt/opencode1 --no-audit --no-fund "opencode-ai@$OPENCODE1_VERSION" && \
    npm install --prefix /opt/opencode1-config-deps --no-audit --no-fund --save-exact \
      "@opencode-ai/plugin@$OPENCODE1_VERSION" && \
    mkdir -p /home/harness && chmod 1777 /home/harness
ENV PATH="/opt/aft/bin:$PATH"
ENV HOME=/home/harness
ENV NODE_PATH="/opt/opencode/node_modules"
WORKDIR /workspace
COPY . /workspace
COPY --from=plugin-builder /packs/*.tgz /opt/aft/packages/aft-opencode.tgz
COPY --from=plugin-builder /plugin/ /opt/aft/plugin/
# Bundle the product RPC client rather than copying Bun's isolated dependency
# symlinks into /workspace or duplicating its port discovery and root hashing.
COPY --from=plugin-builder /status-rpc-client.js /opt/aft/status-rpc-client.js
ENV AFT_OPENCODE2_STATUS_RPC_CLIENT=/opt/aft/status-rpc-client.js
COPY --from=aft-builder /out/ /opt/aft/bin/
ENV AFT_BINARY_PATH=/opt/aft/bin/aft
ENV AFT_E2E_NATIVE_BINARY_PATH=/opt/aft/bin/aft.real
ENV AFT_OPENCODE2_PLUGIN_TARBALL=/opt/aft/packages/aft-opencode.tgz
ENV AFT_OPENCODE2_PLUGIN_DIRECTORY=/opt/aft/plugin/node_modules/@cortexkit/aft-opencode
ENV OPENCODE2_BIN=/opt/opencode/node_modules/@opencode/cli-linux-x64/bin/opencode
ENV OPENCODE1_BIN=/opt/opencode1/node_modules/.bin/opencode
# The V1 host npm-installs @opencode-ai/plugin into its config directory on
# every start and loads no plugin until that finishes; each scenario has a
# fresh config directory, so on CI that download cost most of a row's host
# budget. The harness seeds each V1 config directory from this install, which
# the host then recognises as already done (see seedHostConfigDependencies).
ENV OPENCODE1_CONFIG_DEPENDENCIES=/opt/opencode1-config-deps
ENTRYPOINT ["bun", "tests/docker/opencode2/harness/driver.ts"]
