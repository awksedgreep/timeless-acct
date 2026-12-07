# timeless-acct as a container image, for hosts whose services run as
# Podman or Docker containers. It is a host agent in an image, not a
# contained application: it needs the host's PID, network, and cgroup
# namespaces, the initial user namespace (a rootful runtime), and three
# capabilities. docs/running.md#in-a-container has the run line.

FROM docker.io/library/rust:1.97-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY tools/notices.py ./tools/
COPY LICENSE ./
RUN cargo build --release --locked \
    && python3 tools/notices.py > THIRD-PARTY-LICENSES

FROM docker.io/library/debian:trixie-slim
# The trust store the http sink reaches planes over HTTPS with.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/timeless-acct /usr/bin/timeless-acct
COPY --from=build /src/LICENSE /src/THIRD-PARTY-LICENSES /usr/share/doc/timeless-acct/
LABEL org.opencontainers.image.source="https://github.com/awksedgreep/timeless-acct" \
      org.opencontainers.image.description="System and process accounting history for Linux, in timeless-libsql" \
      org.opencontainers.image.licenses="MIT"
# The host's store, mounted from the host so that it outlives the container.
VOLUME /var/lib/timeless-acct
ENTRYPOINT ["/usr/bin/timeless-acct"]
CMD ["run", "--data-dir", "/var/lib/timeless-acct"]
