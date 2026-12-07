# terminal-share: one Rust binary serving the API and the share page, with the page's engine
# (rioterm, from npm) built in a stage of its own and built in. pipeline-templates' web-app
# suite builds it, runs `--self-test` in it, and pins it in k8s/values.yaml.

# Stage 1: the page's engine. npm installs the locked rioterm through Artifact Keeper, and
# build.mjs copies its module and WebAssembly into web/static/vendor/.
FROM artifacts.home.romaine.life/dockerhub/library/node:22-alpine@sha256:1314fb30ec37592d5845e5a160d522c0e680972aa534549940b8d73bde88481a AS web
WORKDIR /web
ENV NPM_CONFIG_REGISTRY=https://artifacts.home.romaine.life/npm/npm/
COPY web/package.json web/package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY web/build.mjs ./
RUN node build.mjs

# Stage 2: the server, with web/static/ (the page, its font and the engine) built in.
FROM artifacts.home.romaine.life/dockerhub/library/rust:1.99-trixie@sha256:8a4e90c7946b74626488b1446f712c0fe0ed1a596cbd3d871684bc9c5433ae07 AS build
# Crates through Artifact Keeper's cache, as every download at home goes.
RUN printf '[source.crates-io]\nreplace-with = "home"\n\n[source.home]\nregistry = "sparse+https://artifacts.home.romaine.life/cargo/crates/"\n' \
    > "$CARGO_HOME/config.toml"
WORKDIR /src
COPY Cargo.toml Cargo.lock build.rs ./
COPY src ./src
COPY web/static ./web/static
COPY --from=web /web/static/vendor ./web/static/vendor
# Our crates on Forgejo (logline, netclient: Cargo.lock's git sources) ask for a sign-in even to
# read: git fetches them with the job's ci-repo-read token, which the suite passes as the
# BuildKit secret forgejo-git, a git config file mounted for this step alone and never in a
# layer (pipeline-templates suites/README.md, A private repository in an image). Built by hand,
# give it `--secret id=forgejo-git,src=<a git config signing in to Forgejo>`.
# Cargo's downloads and target folder are BuildKit cache mounts, which the runner's Docker keeps
# between builds (PIPT-110), so a build recompiles only what changed. They are this
# repository's own (their ids) and one build's at a time (locked). The binary is copied out,
# since a cache mount isn't part of the image.
RUN --mount=type=secret,id=forgejo-git,target=/root/.gitconfig \
    --mount=type=cache,id=terminal-share-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=terminal-share-cargo-git,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=terminal-share-target,target=/src/target,sharing=locked \
    CARGO_NET_GIT_FETCH_WITH_CLI=true cargo build --release --locked --bin terminal-share \
    && cp target/release/terminal-share /usr/local/bin/terminal-share

FROM artifacts.home.romaine.life/dockerhub/library/debian:trixie-slim@sha256:a72b4433de1cf7d6bae0c4cee74d0547f58601a643b3375f070c51600d63b6b2
# The system's roots, which TLS to auth.romaine.life, Entra and blob storage is checked
# against: the bundle alone, since nothing else here needs apt.
COPY --from=artifacts.home.romaine.life/dockerhub/library/alpine:3.24.2@sha256:294b683cb724975bec92580e1e685676bd4b50bda910ddb8c51d4cabeaec77e6 /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /usr/local/bin/terminal-share /usr/local/bin/terminal-share
EXPOSE 8080
# The pod runs as 65532 (k8s/templates/deployment.yaml), the user the Go image's distroless
# base named nonroot.
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/terminal-share"]
