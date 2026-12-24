# Build and test environment for file-search that works without network access.
#
#   docker build -f .oss-scanner/Dockerfile -t oss-file-search .
#   docker run --rm --network none oss-file-search
#
# Every crate is fetched and every test binary is built while the image is built, so the
# default command (`cargo test --workspace --offline`) needs no network.
FROM rust:1.92-bookworm

RUN rustup component add rustfmt clippy

WORKDIR /src

# Fetch dependencies first so this layer is cached while only sources change.
COPY Cargo.toml Cargo.lock rustfmt.toml ./
COPY crates/file-search-core/Cargo.toml crates/file-search-core/Cargo.toml
COPY crates/file-search-cli/Cargo.toml crates/file-search-cli/Cargo.toml
RUN mkdir -p crates/file-search-core/src crates/file-search-cli/src \
    && touch crates/file-search-core/src/lib.rs \
    && echo 'fn main() {}' > crates/file-search-cli/src/main.rs \
    && cargo fetch --locked \
    && rm -rf crates/file-search-core/src crates/file-search-cli/src

COPY . .

# Build the release binary and every test target now, so running the tests later only links
# nothing new and downloads nothing.
RUN cargo build --release --offline --locked \
    && cargo test --workspace --offline --locked --no-run \
    && cargo clippy --workspace --all-targets --offline --locked -- -D warnings

ENV CARGO_NET_OFFLINE=true
CMD ["cargo", "test", "--workspace", "--offline", "--locked"]
