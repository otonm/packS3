# The release image: only the static program.
FROM rust:1.100.1-slim-trixie@sha256:bdf548b9314415469f081d13981d641e7720fb716ca288af2006993cdf8fd819 AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends musl-tools \
 && rm -rf /var/lib/apt/lists/*
RUN rustup target add x86_64-unknown-linux-musl
WORKDIR /src
COPY . .
ENV CC_x86_64_unknown_linux_musl=musl-gcc CARGO_TARGET_DIR=/target
# The caches stay on the build machine, so that the next build takes seconds.
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/target \
    cargo build --release --locked --target x86_64-unknown-linux-musl -p server \
 && cp /target/x86_64-unknown-linux-musl/release/pbs-s3d /pbs-s3d

FROM scratch
LABEL org.opencontainers.image.source=https://github.com/otonm/pbs-s3d
COPY --from=build /pbs-s3d /pbs-s3d
# nobody:users on Unraid.
USER 99:100
EXPOSE 9443 9080
HEALTHCHECK --interval=30s --timeout=6s --start-period=5m CMD ["/pbs-s3d", "healthcheck"]
ENTRYPOINT ["/pbs-s3d"]
CMD ["serve", "--config", "/config/config.toml"]
