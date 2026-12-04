FROM rust:1.91-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY templates templates
COPY static static
RUN cargo build --release --locked

FROM scratch
COPY --from=build /src/target/release/banko /banko
ENV BANKO_CONFIG=/config/config.json BANKO_STATE=/data/state.json BANKO_LISTEN=0.0.0.0:8080
USER 10001:10001
EXPOSE 8080
ENTRYPOINT ["/banko"]
