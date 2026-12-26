# syntax=docker/dockerfile:1

# trunker-gateway with the web app: no radio code and no SDR libraries. The
# engine (`p25 trunk --gateway`) stays on the machine with the radio and
# connects out to this. How to run it: crates/gateway/README.md, "In a
# container".
#
# Base images are pinned by digest; the tag beside it is only a label. To take
# their security updates, put in the digest that this prints for each tag:
#   docker buildx imagetools inspect node:24-trixie-slim

FROM node:24-trixie-slim@sha256:fc3d17e5f2086c620cceb5410af6a7b1e44e6e3079865fbd991101784c896fe6 AS app
WORKDIR /src/clients
# Corepack fetches the pnpm that package.json names and checks it against the
# hash there. Node 25 and later no longer ship Corepack.
RUN corepack enable pnpm
COPY clients .
# Reports errors to this Sentry project, when given one, as this version.
ARG SENTRY_DSN=""
ARG SENTRY_RELEASE=""
RUN pnpm install --frozen-lockfile && pnpm --filter @trunker/scanner-web build
# Source maps are for Sentry, not for the image.
RUN cp -r apps/scanner-web/dist /with-maps && find apps/scanner-web/dist -name '*.map' -delete

# `docker build --target source-maps --output DIR .` gets them out to upload.
FROM scratch AS source-maps
COPY --from=app /with-maps /

FROM rust:1-trixie@sha256:d8efef4176c256ac3b3a94cb964ce570e37906df5a818b4e8a0993a886b5932f AS gateway
WORKDIR /src
# By name, and never .cargo/config.toml: its target-cpu=native makes a program
# that only runs on processors like the build machine's. Docker ignores
# .dockerignore when the context is piped in, so that cannot keep it out.
COPY Cargo.toml Cargo.lock ./
COPY crates crates
# Release builds here keep debug information for profiling; the image does not.
RUN cargo build --locked --release -p trunker-gateway --config profile.release.debug=0 --config profile.release.strip=true

# glibc, CA certificates and a user without rights (65532); no shell.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd
COPY --from=gateway /src/target/release/trunker-gateway /usr/local/bin/trunker-gateway
COPY --from=app /src/clients/apps/scanner-web/dist /app
EXPOSE 7360
ENTRYPOINT ["trunker-gateway", "--app-dir", "/app"]
