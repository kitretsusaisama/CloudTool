FROM ubuntu:24.04
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      bash coreutils openssl tar \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /kit
ENTRYPOINT ["/bin/bash"]
