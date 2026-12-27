FROM rust:1.95-bookworm AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM debian:12-slim
COPY --from=build /build/target/release/ekido-inference /usr/local/bin/
ENV EKIDO_INFERENCE_ADDR=0.0.0.0:8020 RUST_LOG=info HOME=/data
USER 10001:10001
EXPOSE 8020
CMD ["/usr/local/bin/ekido-inference"]
