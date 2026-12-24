FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY config.example.toml ./
COPY src ./src
RUN cargo build --release --locked

FROM alpine:3.25
RUN apk add --no-cache ca-certificates tzdata \
 && adduser -D -u 10001 app
WORKDIR /app
COPY --from=build /src/target/release/iptv-proxy /app/iptv-proxy
RUN mkdir -p /app/cache && chown -R app:app /app
USER app
VOLUME /app/cache
EXPOSE 8080
ENV RUST_LOG=info
ENTRYPOINT ["/app/iptv-proxy"]
