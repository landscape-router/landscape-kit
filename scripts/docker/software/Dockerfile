# lkit 常用软件（Docker）多发行版 E2E 的构建器：只产出生产二进制，供各发行版容器挂载。
ARG RUST_IMAGE=rust:1.97.1-bookworm@sha256:77fac8b98f9f46062bb680b6d25d5bcaabfc400143952ebc572e924bcbedc3fa
ARG DEBIAN_IMAGE=debian:12.11-slim@sha256:b1a741487078b369e78119849663d7f1a5341ef2768798f7b7406c4240f86aef

FROM ${RUST_IMAGE} AS builder
WORKDIR /workspace
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY .cargo ./.cargo
COPY crates ./crates
COPY lkit-cli/Cargo.toml lkit-cli/build.rs ./lkit-cli/
COPY lkit-cli/locales ./lkit-cli/locales
COPY lkit-cli/src ./lkit-cli/src
COPY landscape-terrain-proto ./landscape-terrain-proto
COPY landscape-flare/Cargo.toml ./landscape-flare/
RUN cargo build --locked --release -p lkit-cli --bin lkit \
    && mkdir -p /output \
    && cp target/release/lkit /output/lkit \
    && rm -rf target

FROM ${DEBIAN_IMAGE}
COPY --from=builder /output/lkit /output/lkit
