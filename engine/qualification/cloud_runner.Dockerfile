ARG BASE_IMAGE
FROM ${BASE_IMAGE}
WORKDIR /qualification
COPY runner-requirements.txt /qualification/runner-requirements.txt
RUN python -m pip install --no-cache-dir --disable-pip-version-check \
    --requirement /qualification/runner-requirements.txt
COPY aks_distributed_compare.py /qualification/aks_distributed_compare.py
COPY aks_504m_policy.py /qualification/aks_504m_policy.py
COPY manifest_integrity.py /qualification/manifest_integrity.py
COPY trino_result_contract.py /qualification/trino_result_contract.py
COPY trino_client_contract.py /qualification/trino_client_contract.py
COPY artifact_identity.py /qualification/artifact_identity.py
COPY fixtures/trino-client-contract.json /qualification/fixtures/trino-client-contract.json
USER 10001:10001
ENTRYPOINT ["python", "/qualification/aks_distributed_compare.py"]
