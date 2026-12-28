FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
# Fewer jobs need less memory: worth it on a server that runs other things.
ARG JOBS=4
# The caches keep an update from building every library again.
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/src/target \
    cargo build --release --locked --jobs ${JOBS} && cp target/release/agentlink /agentlink

FROM debian:bookworm-slim
RUN useradd --system --uid 10001 agentlink && install -d -o agentlink -m 700 /data
COPY --from=build /agentlink /usr/local/bin/agentlink
USER agentlink
ENV AGENTLINK_ADDR=0.0.0.0:7800 AGENTLINK_DATA=/data
VOLUME /data
EXPOSE 7800
# The server stops on Ctrl+C, not on SIGTERM.
STOPSIGNAL SIGINT
ENTRYPOINT ["agentlink"]
