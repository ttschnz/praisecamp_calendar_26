# syntax=docker/dockerfile:1
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked \
 && cp target/release/praisecamp-ics /praisecamp-ics

FROM alpine:3
COPY --from=build /praisecamp-ics /usr/local/bin/praisecamp-ics
RUN mkdir /data && chown nobody:nobody /data
USER nobody
ENV LISTEN_ADDR=0.0.0.0:1234 \
    CACHE_FILE=/data/calendar.ics
VOLUME /data
EXPOSE 1234
ENTRYPOINT ["/usr/local/bin/praisecamp-ics"]
