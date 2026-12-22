# multica-fleet portal. Build from the repository root:
#   docker build -f images/portal/Dockerfile .
# Templates and static files (htmx, xterm.js) are compiled into the binary.
# Dependencies are compiled in their own layer (cargo-chef), keyed on Cargo.toml/Cargo.lock only: CI
# keeps layers (GHA cache) but not `--mount=type=cache` directories, so a code change rebuilds only
# our crates.
FROM docker.io/library/rust:1-trixie AS chef
RUN cargo install cargo-chef --locked
WORKDIR /src

FROM chef AS plan
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build
COPY --from=plan /src/recipe.json recipe.json
RUN cargo chef cook --release --locked -p portal --recipe-path recipe.json
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY charts/multica-fleet/crds ./charts/multica-fleet/crds
RUN cargo build --release --locked -p portal && install -D -m 0755 target/release/portal /out/portal

FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=build /out/portal /usr/local/bin/portal
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/portal"]
LABEL org.opencontainers.image.title="multica-fleet-portal" \
      org.opencontainers.image.licenses="MIT"
