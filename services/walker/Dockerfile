# ── Build stage: install Python deps into /install ────────────────────
FROM python:3.11-slim-bookworm AS deps

RUN apt-get update && apt-get install -y --no-install-recommends \
        gcc g++ libgdal-dev gdal-bin libgeos-dev libproj-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /deps
COPY requirements.txt .
RUN pip install --no-cache-dir --prefix=/install -r requirements.txt

# ── Runtime stage ─────────────────────────────────────────────────────
FROM python:3.11-slim-bookworm

RUN apt-get update && apt-get install -y --no-install-recommends \
        libgdal32 libgeos-c1v5 libproj25 \
        postgresql-client procps \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -r -u 1001 -m walker

COPY --from=deps /install /usr/local

WORKDIR /app
COPY vendor/ /app/vendor/
COPY walk_build.py db.py poll.sh /app/
COPY scripts/ /app/scripts/  

RUN chmod +x /app/poll.sh && chown -R walker:walker /app \
 && mkdir -p /state/cache /state/gtfs /state/osm \
 && chown -R walker:walker /state

USER walker
ENTRYPOINT ["/app/poll.sh"]