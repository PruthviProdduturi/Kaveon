# Built remotely in ACR from the same immutable API image used by the
# qualification namespace. This is an AKS Job payload, not a local runtime.
ARG BASE_IMAGE
FROM ${BASE_IMAGE}

USER 0:0
WORKDIR /qualification
ARG PIP_INDEX_URL=https://pypi.org/simple
COPY trino-client-requirements.txt /qualification/requirements.txt
RUN python -m pip install --no-cache-dir --target /opt/trino-client \
      --index-url "${PIP_INDEX_URL}" -r /qualification/requirements.txt
ENV PYTHONPATH=/opt/trino-client:/qualification \
    PYTHONDONTWRITEBYTECODE=1
COPY trino_client_contract.py artifact_identity.py /qualification/
COPY fixtures/trino-client-contract.json /qualification/fixtures/trino-client-contract.json
USER 10001:10001
ENTRYPOINT ["python", "/qualification/trino_client_contract.py"]
