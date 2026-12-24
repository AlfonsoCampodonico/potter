# potter with everything its namespace executor needs, to build images in a container or a pod
# (docs/kubernetes.md). Build it from the repository root:
#   docker build -f deploy/Dockerfile -t potter .
FROM rust:1.99-trixie AS build
WORKDIR /src
COPY . .
RUN set -eu; \
    cargo build --locked --release -p potter; \
    vmkit=$(cargo metadata --locked --format-version 1 | grep -o '"[^"]*/vmkit-[^"]*/Cargo.toml"' | sort -u | head -1 | tr -d '"'); \
    cargo build --locked --release --manifest-path "$vmkit" --bin vmkit-sandbox --target-dir target; \
    install -Dt /out target/release/potter target/release/vmkit-sandbox

FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git iproute2 libcap2-bin nftables passt uidmap \
    # File capabilities instead of setuid root: as root without CAP_SYS_ADMIN, which an unprivileged
    # container lacks, the kernel refuses the write to a uid_map.
    && chmod u-s /usr/bin/newuidmap /usr/bin/newgidmap \
    && setcap cap_setuid=ep /usr/bin/newuidmap \
    && setcap cap_setgid=ep /usr/bin/newgidmap \
    && rm -rf /var/lib/apt/lists/* \
    # The highest id of a pod with its own user namespace (hostUsers: false), which has ids 0 to
    # 65535: potter then maps the ones below it. Elsewhere it takes the second range.
    && groupadd --gid 65535 potter \
    && useradd --uid 65535 --gid 65535 --create-home potter \
    && printf 'potter:%s\n' 1:65534 100000:65536 | tee /etc/subuid > /etc/subgid \
    && install -d -o potter -g potter /var/lib/potter
COPY --from=build /out/potter /out/vmkit-sandbox /usr/local/bin/
ENV POTTER_HOME=/var/lib/potter/potter KILN_HOME=/var/lib/potter/kiln
USER 65535:65535
VOLUME /var/lib/potter
ENTRYPOINT ["potter"]
