FROM rust:1.101-alpine@sha256:8d4d01b8a90fa378730b35ca7a07c6dae02c95a3b4ca5e4905807206f26ae997 AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN cargo build --release --locked -p lilypad-server && mkdir /data

FROM scratch
LABEL org.opencontainers.image.licenses=MIT
COPY LICENSE /LICENSE
COPY --from=build /src/target/release/lilypad-server /lilypad-server
COPY --from=build --chown=1000:1000 /data /data
USER 1000:1000
ENV LILYPAD_DATA=/data
VOLUME /data
EXPOSE 5459/tcp 5459/udp
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s CMD ["/lilypad-server", "health"]
ENTRYPOINT ["/lilypad-server"]
