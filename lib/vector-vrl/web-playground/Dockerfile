# Build with the Vector repository root as the context.
FROM rust:1.100.0-bookworm AS build

# Match the wasm-pack version used by scripts/environment/prepare.sh.
RUN apt-get update && apt-get install -y --no-install-recommends clang llvm \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add wasm32-unknown-unknown \
    && cargo install --locked --version 0.15.0 wasm-pack

ENV CC_wasm32_unknown_unknown=clang \
    AR_wasm32_unknown_unknown=llvm-ar

WORKDIR /vector
COPY . .

WORKDIR /vector/lib/vector-vrl/web-playground
RUN wasm-pack build --target web --out-dir public/pkg --locked \
    && rm -f public/LICENSE \
    && cp /vector/LICENSE public/LICENSE

FROM nginx:alpine
COPY --from=build /vector/lib/vector-vrl/web-playground/public/ /usr/share/nginx/html/
EXPOSE 80
