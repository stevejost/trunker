# syntax=docker/dockerfile:1

# trunker-gateway with the web app: no radio code and no SDR libraries. The
# engine (`p25 trunk --gateway`) stays on the machine with the radio and
# connects out to this. How to run it: crates/gateway/README.md, "In a
# container".

FROM node:24-trixie-slim AS app
WORKDIR /src/clients
RUN npm install --global pnpm@12.16.1
COPY clients .
RUN pnpm install --frozen-lockfile && pnpm --filter @trunker/scanner-web build

FROM rust:1-trixie AS gateway
WORKDIR /src
# By name, and never .cargo/config.toml: its target-cpu=native makes a program
# that only runs on processors like the build machine's. Docker ignores
# .dockerignore when the context is piped in, so that cannot keep it out.
COPY Cargo.toml Cargo.lock ./
COPY crates crates
# Release builds here keep debug information for profiling; the image does not.
RUN cargo build --locked --release -p trunker-gateway --config profile.release.debug=0 --config profile.release.strip=true

# glibc, CA certificates and a user without rights (65532); no shell.
FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=gateway /src/target/release/trunker-gateway /usr/local/bin/trunker-gateway
COPY --from=app /src/clients/apps/scanner-web/dist /app
EXPOSE 7360
ENTRYPOINT ["trunker-gateway", "--app-dir", "/app"]
