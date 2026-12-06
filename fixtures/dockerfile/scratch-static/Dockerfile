# Config-only instructions on scratch, and a COPY that sets the mode.
FROM scratch
COPY --chmod=0755 bin /bin
LABEL org.opencontainers.image.title="scratch-static" dev.potter.fixture="dockerfile"
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=30s --timeout=3s --retries=2 CMD ["/bin/hello", "--health"]
VOLUME /data
ENTRYPOINT ["/bin/hello"]
