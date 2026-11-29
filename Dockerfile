# Build
FROM rust:1-bookworm AS build
WORKDIR /app
COPY Cargo.toml Cargo.lock build.rs ./
COPY src src
COPY migrations migrations
COPY static static
RUN cargo build --release

# Run
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* && mkdir -p /data
WORKDIR /app
COPY --from=build /app/target/release/kedai /usr/local/bin/kedai
# static files are served from the build path (/app/static)
COPY static static
ENV KEDAI_DB=sqlite:///data/kedai.db
EXPOSE 3000
CMD ["kedai"]
