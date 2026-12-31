FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
# Dependencies only (stub main): this layer stays cached until Cargo.* change
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release --locked && rm -rf src
COPY . .
# touch: the stub binary is newer than the checked-out sources
RUN touch src/main.rs && cargo build --release --locked

FROM debian:trixie-slim
COPY --from=build /src/target/release/reading-notes /usr/local/bin/reading-notes
USER 1000:1000
EXPOSE 8080
ENTRYPOINT ["reading-notes"]
CMD ["serve"]
