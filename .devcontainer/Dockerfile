# The packaged app needs at least the glibc of this image: 2.39, as nsh itself does.
FROM ubuntu:24.04

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential ca-certificates clang curl git libgtk-4-dev musl-tools \
        openjdk-17-jdk-headless pkg-config python3 rustup unzip \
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
ADD --checksum=sha256:518c8536ce9c4bbcf47b5827af70404027a2bb7d287c05f1537d0dbbdd4dc287 \
    https://github.com/longbridge/nsh/releases/download/v0.11.0/nsh-linux-x86_64.tar.gz /tmp/nsh/
ADD --checksum=sha256:4684cd0e68c5d2620d7906829942a6c2854c7e9c6095bf5af72810ef7eb69fec \
    https://github.com/longbridge/nsh/releases/download/v0.11.0/nsh-android.tar.gz /tmp/nsh/
RUN for archive in /tmp/nsh/*; do tar -xzf "$archive" -C /opt; done \
    && ln -s /opt/nsh/bin/nsh /usr/local/bin/nsh \
    && rm -r /tmp/nsh

USER ubuntu
RUN rustup set profile minimal \
    && rustup default 1.99.1 \
    && rustup target add x86_64-unknown-linux-musl aarch64-linux-android x86_64-linux-android \
    && rustup component add rustfmt clippy \
    && mkdir -p -m 700 /home/ubuntu/.local/share/lansync-build/signing
ENV PATH=/home/ubuntu/.cargo/bin:$PATH CARGO_TARGET_DIR=/home/ubuntu/.cache/lansync/target
