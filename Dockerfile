FROM rust:1.97-alpine@sha256:3c38f3f82c2f3d73da3b38e18d279393a04cb43ddded0e35088a8c3324d40900 AS build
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
