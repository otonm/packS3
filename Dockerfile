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
 && cp /target/x86_64-unknown-linux-musl/release/packs3 /packs3

FROM scratch
LABEL org.opencontainers.image.source=https://github.com/otonm/packS3
COPY --from=build /packs3 /packs3
# nobody:users on Unraid. If the container is started as root, the program gives new folders to this
# user and then goes on as this user.
ENV PACKS3_USER=99:100
USER 99:100
EXPOSE 9443 9080
HEALTHCHECK --interval=30s --timeout=6s --start-period=5m CMD ["/packs3", "healthcheck", "--config", "/config/config.toml"]
ENTRYPOINT ["/packs3"]
CMD ["serve", "--config", "/config/config.toml"]
