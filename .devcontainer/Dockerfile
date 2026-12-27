# The packaged app needs at least the glibc of this image: 2.39, as nsh itself does.
FROM ubuntu:24.04

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential ca-certificates clang curl file git libgtk-4-dev \
        openjdk-17-jdk-headless pkg-config python3-xxhash rustup unzip \
    && rm -rf /var/lib/apt/lists/*

ENV ANDROID_HOME=/opt/android-sdk
ENV ANDROID_NDK_HOME=${ANDROID_HOME}/ndk/27.3.13750724
ADD --checksum=sha256:2d2d50857e4eb553af5a6dc3ad507a17adf43d115264b1afc116f95c92e5e258 \
    https://dl.google.com/android/repository/commandlinetools-linux-11076708_latest.zip /tmp/android.zip
RUN unzip -q /tmp/android.zip -d /tmp \
    && yes | /tmp/cmdline-tools/bin/sdkmanager --sdk_root="$ANDROID_HOME" \
        'platforms;android-34' 'build-tools;35.0.0' 'ndk;27.3.13750724' \
    && rm -rf /tmp/android.zip /tmp/cmdline-tools /root/.android

# nsh builds against the crates of its own version, so keep both in step.
ADD --checksum=sha256:2458511b198e31e2c561a5ca4ac34bc84d0f4bcf3359eff6980d3c23385087b5 \
    https://github.com/longbridge/nsh/releases/download/v0.11.1/nsh-linux-x86_64.tar.gz /tmp/nsh/
ADD --checksum=sha256:551749d79b656a8e786e6e30d475a055b6c01798676589b17dfd4e08494f8f89 \
    https://github.com/longbridge/nsh/releases/download/v0.11.1/nsh-android.tar.gz /tmp/nsh/
RUN for archive in /tmp/nsh/*; do tar -xzf "$archive" -C /opt; done \
    && ln -s /opt/nsh/bin/nsh /usr/local/bin/nsh \
    && rm -r /tmp/nsh

# appimagetool would otherwise download whichever runtime is the latest.
ADD --chmod=755 --checksum=sha256:ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0 \
    https://github.com/AppImage/appimagetool/releases/download/1.9.1/appimagetool-x86_64.AppImage /opt/appimage/tool
ADD --chmod=644 --checksum=sha256:2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d \
    https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64 /opt/appimage/runtime
ADD --chmod=644 --checksum=sha256:aa154fc9070614bbe7921f89db11efd1dba7a1f3a41685958110e2230f9c0ca1 \
    https://raw.githubusercontent.com/AppImage/type2-runtime/20251108/LICENSE /opt/appimage/LICENSE
RUN printf '#!/bin/sh\nexec /opt/appimage/tool --runtime-file /opt/appimage/runtime "$@"\n' \
        >/usr/local/bin/appimagetool \
    && chmod +x /usr/local/bin/appimagetool

USER ubuntu
RUN rustup set profile minimal \
    && rustup default 1.99.1 \
    && rustup target add x86_64-unknown-linux-musl aarch64-linux-android x86_64-linux-android \
    && rustup component add rustfmt clippy \
    && mkdir -p -m 700 /home/ubuntu/.local/share/lansync-build/signing
ENV PATH=/home/ubuntu/.cargo/bin:$PATH CARGO_TARGET_DIR=/home/ubuntu/.cache/lansync/target
