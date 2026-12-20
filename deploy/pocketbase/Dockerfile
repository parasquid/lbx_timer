FROM alpine:3.22 AS pocketbase-download

ARG PB_VERSION=0.43.1
ARG TARGETARCH

RUN apk add --no-cache ca-certificates curl unzip

RUN --mount=type=bind,from=pocketbase_archive,target=/tmp/pocketbase-archive,ro \
    set -eu; \
    case "${TARGETARCH:-amd64}" in \
      amd64) asset_arch=amd64; expected_sha=1e36956cd0bffa047fc62974cb42d190964eb33658952c9dbf9bd3aa3d5b3d2f ;; \
      *) echo "Unsupported PocketBase target architecture: ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    asset="pocketbase_${PB_VERSION}_linux_${asset_arch}.zip"; \
    if [ -f "/tmp/pocketbase-archive/${asset}" ]; then \
      cp "/tmp/pocketbase-archive/${asset}" "/tmp/${asset}"; \
    else \
      curl --fail --location --silent --show-error \
        "https://ganigeorgiev.com/meta/pocketbase/pocketbase/download/v${PB_VERSION}/${asset}" \
        --output "/tmp/${asset}"; \
    fi; \
    printf '%s  %s\n' "${expected_sha}" "/tmp/${asset}" | sha256sum -cs -; \
    unzip -q "/tmp/${asset}" pocketbase -d /tmp/pocketbase-bin; \
    chmod 0555 /tmp/pocketbase-bin/pocketbase

FROM alpine:3.22

RUN apk add --no-cache ca-certificates sqlite \
    && addgroup -S -g 10001 pocketbase \
    && adduser -S -D -H -u 10001 -G pocketbase pocketbase \
    && mkdir -p /pb/pb_data /pb/pb_hooks /pb/pb_migrations \
    && chown -R pocketbase:pocketbase /pb

COPY --from=pocketbase-download /tmp/pocketbase-bin/pocketbase /usr/local/bin/pocketbase
COPY --chown=pocketbase:pocketbase pb_hooks/ /pb/pb_hooks/
COPY --chown=pocketbase:pocketbase pb_migrations/ /pb/pb_migrations/
COPY --chown=pocketbase:pocketbase start.sh /pb/start.sh
RUN chmod 0555 /pb/start.sh

WORKDIR /pb
USER 10001:10001
EXPOSE 8090
VOLUME ["/pb/pb_data"]

ENTRYPOINT ["/pb/start.sh"]
CMD ["serve", "--http=0.0.0.0:8090", "--dir=/pb/pb_data", "--migrationsDir=/pb/pb_migrations", "--hooksDir=/pb/pb_hooks", "--hooksWatch=false", "--automigrate=false", "--dev=false"]
