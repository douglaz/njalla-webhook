FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && \
    rm -rf /var/lib/apt/lists/*

COPY --chmod=755 target/release/njalla-webhook /usr/local/bin/njalla-webhook

ENV WEBHOOK_HOST=all
ENV WEBHOOK_PORT=8888

EXPOSE 8888
USER 65532:65532
STOPSIGNAL SIGTERM
CMD ["/usr/local/bin/njalla-webhook"]
