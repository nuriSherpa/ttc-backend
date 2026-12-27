FROM python:3.12-slim
WORKDIR /app
RUN apt-get update && apt-get install -y --no-install-recommends libexpat1 && rm -rf /var/lib/apt/lists/*
COPY requirements-pipeline.txt ./
RUN pip install --no-cache-dir -r requirements-pipeline.txt
RUN python -c "import duckdb; duckdb.connect().execute('INSTALL spatial')"
COPY pipeline ./pipeline
CMD ["python", "-m", "pipeline.addresses_durham"]
