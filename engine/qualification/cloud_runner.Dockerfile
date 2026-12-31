ARG BASE_IMAGE
FROM ${BASE_IMAGE}
ARG BASE_IMAGE
ARG SOURCE_REVISION=unknown
ARG SOURCE_MANIFEST_SHA256=unknown
ARG QUALIFICATION_SCOPE=trino-504m-cloud
LABEL org.opencontainers.image.revision=${SOURCE_REVISION} \
      com.kaveon.source-manifest-sha256=${SOURCE_MANIFEST_SHA256} \
      com.kaveon.source-dirty=true \
      com.kaveon.qualification=${QUALIFICATION_SCOPE} \
      com.kaveon.base-image=${BASE_IMAGE}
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
