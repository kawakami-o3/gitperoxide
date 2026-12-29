FROM rust:bookworm
RUN apt-get update -q \
 && apt-get install -q -y libcurl4-openssl-dev libexpat1-dev zlib1g-dev libssl-dev xz-utils rsync \
 && rm -rf /var/lib/apt/lists/*
# scripts/linux/test.sh passes the version from .github/actions/install-git/action.yml.
ARG GIT_VERSION
ARG GIT_SOURCE_SHA256
RUN test -n "$GIT_VERSION" && test -n "$GIT_SOURCE_SHA256" \
 && cd /tmp \
 && releases=https://cdn.kernel.org/pub/software/scm/git/testing \
 && curl -fsSL -o git.tar.xz "$releases/git-$GIT_VERSION.tar.xz" \
 && echo "$GIT_SOURCE_SHA256  git.tar.xz" | sha256sum -c - \
 && tar -xJf git.tar.xz \
 && make -C "git-$GIT_VERSION" -j"$(nproc)" prefix=/opt/git \
      NO_GETTEXT=1 NO_TCLTK=1 NO_PERL=1 NO_PYTHON=1 install \
 && rm -rf /tmp/git*
ENV PATH=/opt/git/bin:$PATH
RUN git --version
WORKDIR /work
