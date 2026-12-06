# Org server image. Build from the repository root:
#   docker build -t fleetcomms-server .
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release -p fleetcomms-server

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --home /data fleetcomms && mkdir -p /data && chown fleetcomms /data
COPY --from=build /src/target/release/fleetcomms-server /usr/local/bin/fleetcomms-server
USER fleetcomms
VOLUME /data
ENV FLEETCOMMS_CONFIG=/etc/fleetcomms/fleetcomms.toml
ENTRYPOINT ["fleetcomms-server"]
CMD ["serve"]
