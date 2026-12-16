FROM ubuntu:26.04

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential ca-certificates curl git libgtk-4-dev musl-tools \
        openjdk-17-jdk-headless pkg-config python3 rustup unzip zip \
    && pkg-config --print-errors --exists 'gtk4 >= 4.14' \
    && rm -rf /var/lib/apt/lists/*

ENV ANDROID_HOME=/opt/android-sdk \
    NSH_ANDROID_AAR=/opt/nsh/nsh.aar
ENV ANDROID_NDK_HOME=${ANDROID_HOME}/ndk/27.3.13750724

RUN curl -fsSL --retry 3 https://dl.google.com/android/repository/commandlinetools-linux-11076708_latest.zip -o /tmp/android-tools.zip \
    && echo '2d2d50857e4eb553af5a6dc3ad507a17adf43d115264b1afc116f95c92e5e258  /tmp/android-tools.zip' | sha256sum -c - \
    && mkdir -p "$ANDROID_HOME/cmdline-tools" \
    && unzip -q /tmp/android-tools.zip -d "$ANDROID_HOME/cmdline-tools" \
    && mv "$ANDROID_HOME/cmdline-tools/cmdline-tools" "$ANDROID_HOME/cmdline-tools/latest" \
    && yes | "$ANDROID_HOME/cmdline-tools/latest/bin/sdkmanager" --sdk_root="$ANDROID_HOME" \
        'platforms;android-35' 'build-tools;35.0.0' 'ndk;27.3.13750724' \
    && test -f "$ANDROID_HOME/platforms/android-35/android.jar" \
    && test -x "$ANDROID_HOME/build-tools/35.0.0/apksigner" \
    && test -x "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin/clang" \
    && rm -rf /tmp/android-tools.zip /root/.android

RUN curl -fsSL --retry 3 https://github.com/longbridge/nsh/releases/download/v0.10.0/nsh-embed-android.zip -o /tmp/nsh.zip \
    && mkdir -p /opt/nsh \
    && unzip -p /tmp/nsh.zip '*nsh.aar' > "$NSH_ANDROID_AAR" \
    && echo "9fc0b6373dbbbbeab8941216e7a612663763fe2611647b791c57dc67acd41af7  $NSH_ANDROID_AAR" | sha256sum -c - \
    && rm /tmp/nsh.zip

USER ubuntu
ENV CARGO_TARGET_DIR=/home/ubuntu/.cache/lansync/target
RUN rustup set profile minimal \
    && rustup default 1.99.1 \
    && rustup target add x86_64-unknown-linux-musl aarch64-linux-android x86_64-linux-android \
    && mkdir -p -m 700 /home/ubuntu/.local/share/lansync-build/signing
