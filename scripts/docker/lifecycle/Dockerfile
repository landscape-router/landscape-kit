ARG RUST_IMAGE=rust:1.97.1-bookworm@sha256:77fac8b98f9f46062bb680b6d25d5bcaabfc400143952ebc572e924bcbedc3fa
ARG DEBIAN_IMAGE=debian:12.11-slim@sha256:b1a741487078b369e78119849663d7f1a5341ef2768798f7b7406c4240f86aef

FROM ${RUST_IMAGE} AS builder
ARG TARGETARCH
WORKDIR /workspace
COPY Cargo.toml Cargo.lock rustfmt.toml rust-toolchain.toml ./
COPY .cargo ./.cargo
COPY crates ./crates
# These binaries depend on the repository and fixture crates. Keep the
# publisher (including the S3 SDK) reusable across CLI-only edits.
COPY lkit-cli/Cargo.toml ./lkit-cli/
COPY landscape-terrain-proto ./landscape-terrain-proto
COPY landscape-flare/Cargo.toml ./landscape-flare/
# Share third-party dependencies between the two build steps. A persistent
# builder may have seen another checkout, so rebuild local crates on a layer miss.
RUN --mount=type=cache,id=lkit-lifecycle-ci-${TARGETARCH},target=/workspace/target,sharing=locked \
    cargo clean --locked --profile ci --workspace \
    && cargo build --locked --profile ci -p lkit-publish --bin lkit-publish \
    && cargo build --locked --profile ci -p lkit-test-fixture \
       --bin lkit-fixture-release --bin landscape-webserver --bin lkit-test-systemctl \
    && mkdir -p /output/bin \
    && cp target/ci/lkit-publish target/ci/lkit-fixture-release \
       target/ci/landscape-webserver target/ci/lkit-test-systemctl /output/bin/ \
    && strip --strip-unneeded /output/bin/landscape-webserver
COPY lkit-cli/build.rs ./lkit-cli/
COPY lkit-cli/locales ./lkit-cli/locales
COPY lkit-cli/src ./lkit-cli/src
RUN --mount=type=cache,id=lkit-lifecycle-ci-${TARGETARCH},target=/workspace/target,sharing=locked \
    cargo clean --locked --profile ci --workspace \
    && cargo build --locked --profile ci --features test-support -p lkit-cli --bin lkit \
    && cp target/ci/lkit /output/bin/

FROM ${DEBIAN_IMAGE}
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
       ca-certificates curl iproute2 procps python3 util-linux \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /output/bin/ /usr/local/bin/
COPY scripts/docker/lifecycle/run-service.sh scripts/docker/lifecycle/run-scenarios.sh scripts/docker/lifecycle/rustfs-proxy.py scripts/lib/rustfs-test.sh /usr/local/lib/lkit-e2e/
RUN chmod 0755 /usr/local/lib/lkit-e2e/run-service.sh /usr/local/lib/lkit-e2e/run-scenarios.sh /usr/local/lib/lkit-e2e/rustfs-test.sh
CMD ["/usr/local/lib/lkit-e2e/run-service.sh"]
