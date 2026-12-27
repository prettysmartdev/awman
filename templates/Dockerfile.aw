FROM {{AWMAN_BASE_IMAGE}}
USER root
ENV HOME=/root PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:$PATH
SHELL ["/bin/bash", "-eo", "pipefail", "-c"]
ENTRYPOINT []
CMD ["/bin/bash"]
LABEL awman.agent="aw" awman.agent.cli.version="0.3.0"

# DRAFT: replace every UNPUBLISHED marker with the independently reviewed release input.
# The preparation lock is constructed from these reviewed component digests; aw check
# consumes it without updating tags. Never run aw update as part of this build.
RUN AW_VERSION=0.3.0; \
    case "$(uname -m)" in x86_64|amd64) AW_ARCH=x86_64; AW_SHA=UNPUBLISHED_X86_64_SHA256 ;; aarch64|arm64) AW_ARCH=aarch64; AW_SHA=UNPUBLISHED_AARCH64_SHA256 ;; *) echo "awman: aw ${AW_VERSION} has no Linux package for architecture '$(uname -m)' (supported: x86_64, aarch64)" >&2; exit 1 ;; esac; \
    PIN_driver_default=UNPUBLISHED_DRIVER_DEFAULT_SHA256; \
    PIN_input_stdin=UNPUBLISHED_INPUT_STDIN_SHA256; \
    PIN_context_basic=UNPUBLISHED_CONTEXT_BASIC_SHA256; \
    PIN_gate_ask=UNPUBLISHED_GATE_ASK_SHA256; \
    PIN_output_cli=UNPUBLISHED_OUTPUT_CLI_SHA256; \
    PIN_model_anthropic=UNPUBLISHED_MODEL_ANTHROPIC_SHA256; \
    PIN_model_openai=UNPUBLISHED_MODEL_OPENAI_SHA256; \
    PIN_tools_fs=UNPUBLISHED_TOOLS_FS_SHA256; \
    PIN_context_system=UNPUBLISHED_CONTEXT_SYSTEM_SHA256; \
    PIN_tools_manifest=UNPUBLISHED_TOOLS_MANIFEST_SHA256; \
    PIN_tools_shell=UNPUBLISHED_TOOLS_SHELL_SHA256; \
    PIN_skills=UNPUBLISHED_SKILLS_SHA256; \
    validate_pin() { case "$2" in *[!0-9a-f]*|'') echo "awman: missing or invalid reviewed $1 pin for aw ${AW_VERSION}" >&2; exit 1 ;; esac; [ "${#2}" -eq 64 ] || { echo "awman: missing or invalid reviewed $1 pin for aw ${AW_VERSION}" >&2; exit 1; }; }; \
    validate_pin "archive ${AW_ARCH}" "$AW_SHA"; \
    validate_pin "component driver-default" "$PIN_driver_default"; \
    validate_pin "component input-stdin" "$PIN_input_stdin"; \
    validate_pin "component context-basic" "$PIN_context_basic"; \
    validate_pin "component gate-ask" "$PIN_gate_ask"; \
    validate_pin "component output-cli" "$PIN_output_cli"; \
    validate_pin "component model-anthropic" "$PIN_model_anthropic"; \
    validate_pin "component model-openai" "$PIN_model_openai"; \
    validate_pin "component tools-fs" "$PIN_tools_fs"; \
    validate_pin "component context-system" "$PIN_context_system"; \
    validate_pin "component tools-manifest" "$PIN_tools_manifest"; \
    validate_pin "component tools-shell" "$PIN_tools_shell"; \
    validate_pin "component skills" "$PIN_skills"; \
    AW_ASSET="aw-${AW_VERSION}-${AW_ARCH}-unknown-linux-musl.tar.gz"; \
    curl -fsSL --retry 5 -o "/tmp/${AW_ASSET}" "https://github.com/prettysmartdev/aw/releases/download/v${AW_VERSION}/${AW_ASSET}"; \
    echo "${AW_SHA}  /tmp/${AW_ASSET}" | sha256sum -c -; \
    tar -xzf "/tmp/${AW_ASSET}" -C /tmp aw; install -m 0755 /tmp/aw /usr/local/bin/aw; rm -f /tmp/aw "/tmp/${AW_ASSET}"; \
    { id -u awman >/dev/null 2>&1 || useradd -m -s /bin/bash -d /home/awman awman 2>/dev/null || useradd -s /bin/bash -d /home/awman awman; }; \
    mkdir -p /workspace /awman /home/awman/.agents/skills /home/awman/.cache/aw /home/awman/.local/share/aw; chown -R awman:awman /workspace /awman /home/awman; \
    prep="$(mktemp -d /tmp/aw-prep.XXXXXXXX)"; trap 'rm -rf "$prep"' EXIT; \
    for model in model-anthropic model-openai; do \
      manifest="$prep/$model.toml"; lock="$prep/$model.lock"; \
      printf '[aw]\nmanifest = 1\ndefaults = false\n' > "$manifest"; printf 'version = 1\n' > "$lock"; \
      if true; then printf '\n[[hook]]\nname = "driver-default"\nsource = "aw:driver-default@0.3.0"\nsha256 = "%s"\n' "$PIN_driver_default" >> "$manifest"; printf '\n[[component]]\nhook = "driver-default"\nsource = "aw:driver-default@0.3.0"\nsha256 = "%s"\n' "$PIN_driver_default" >> "$lock"; fi; \
      if true; then printf '\n[[hook]]\nname = "input-stdin"\nsource = "aw:input-stdin@0.3.0"\nsha256 = "%s"\n' "$PIN_input_stdin" >> "$manifest"; printf '\n[[component]]\nhook = "input-stdin"\nsource = "aw:input-stdin@0.3.0"\nsha256 = "%s"\n' "$PIN_input_stdin" >> "$lock"; fi; \
      if true; then printf '\n[[hook]]\nname = "context-basic"\nsource = "aw:context-basic@0.3.0"\nsha256 = "%s"\n' "$PIN_context_basic" >> "$manifest"; printf '\n[[component]]\nhook = "context-basic"\nsource = "aw:context-basic@0.3.0"\nsha256 = "%s"\n' "$PIN_context_basic" >> "$lock"; fi; \
      if true; then printf '\n[[hook]]\nname = "gate-ask"\nsource = "aw:gate-ask@0.3.0"\nsha256 = "%s"\n' "$PIN_gate_ask" >> "$manifest"; printf '\n[[component]]\nhook = "gate-ask"\nsource = "aw:gate-ask@0.3.0"\nsha256 = "%s"\n' "$PIN_gate_ask" >> "$lock"; fi; \
      if true; then printf '\n[[hook]]\nname = "output-cli"\nsource = "aw:output-cli@0.3.0"\nsha256 = "%s"\n' "$PIN_output_cli" >> "$manifest"; printf '\n[[component]]\nhook = "output-cli"\nsource = "aw:output-cli@0.3.0"\nsha256 = "%s"\n' "$PIN_output_cli" >> "$lock"; fi; \
      if [ "$model" = "model-anthropic" ]; then printf '\n[[hook]]\nname = "model-anthropic"\nsource = "aw:model-anthropic@0.3.0"\nsha256 = "%s"\n' "$PIN_model_anthropic" >> "$manifest"; printf '\n[[component]]\nhook = "model-anthropic"\nsource = "aw:model-anthropic@0.3.0"\nsha256 = "%s"\n' "$PIN_model_anthropic" >> "$lock"; printf '%s\n' 'config = { model = "claude-haiku-5-5", api_key = { env = "ANTHROPIC_API_KEY" } }' >> "$manifest"; fi; \
      if [ "$model" = "model-openai" ]; then printf '\n[[hook]]\nname = "model-openai"\nsource = "aw:model-openai@0.3.0"\nsha256 = "%s"\n' "$PIN_model_openai" >> "$manifest"; printf '\n[[component]]\nhook = "model-openai"\nsource = "aw:model-openai@0.3.0"\nsha256 = "%s"\n' "$PIN_model_openai" >> "$lock"; printf '%s\n' 'config = { model = "gpt-6-luna", api_key = { env = "OPENAI_API_KEY" } }' >> "$manifest"; fi; \
      if true; then printf '\n[[hook]]\nname = "tools-fs"\nsource = "aw:tools-fs@0.3.0"\nsha256 = "%s"\n' "$PIN_tools_fs" >> "$manifest"; printf '\n[[component]]\nhook = "tools-fs"\nsource = "aw:tools-fs@0.3.0"\nsha256 = "%s"\n' "$PIN_tools_fs" >> "$lock"; fi; \
      if true; then printf '\n[[hook]]\nname = "context-system"\nsource = "aw:context-system@0.3.0"\nsha256 = "%s"\n' "$PIN_context_system" >> "$manifest"; printf '\n[[component]]\nhook = "context-system"\nsource = "aw:context-system@0.3.0"\nsha256 = "%s"\n' "$PIN_context_system" >> "$lock"; fi; \
      if true; then printf '\n[[hook]]\nname = "tools-manifest"\nsource = "aw:tools-manifest@0.3.0"\nsha256 = "%s"\n' "$PIN_tools_manifest" >> "$manifest"; printf '\n[[component]]\nhook = "tools-manifest"\nsource = "aw:tools-manifest@0.3.0"\nsha256 = "%s"\n' "$PIN_tools_manifest" >> "$lock"; fi; \
      if true; then printf '\n[[hook]]\nname = "tools-shell"\nsource = "aw:tools-shell@0.3.0"\nsha256 = "%s"\n' "$PIN_tools_shell" >> "$manifest"; printf '\n[[component]]\nhook = "tools-shell"\nsource = "aw:tools-shell@0.3.0"\nsha256 = "%s"\n' "$PIN_tools_shell" >> "$lock"; fi; \
      if true; then printf '\n[[hook]]\nname = "skills"\nsource = "aw:skills@0.3.0"\nsha256 = "%s"\n' "$PIN_skills" >> "$manifest"; printf '\n[[component]]\nhook = "skills"\nsource = "aw:skills@0.3.0"\nsha256 = "%s"\n' "$PIN_skills" >> "$lock"; fi; \
    done; chown -R awman:awman "$prep"; \
    su -s /bin/bash awman -c 'env -i HOME=/home/awman PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin LANG=C.UTF-8 AW_CACHE_DIR=/home/awman/.cache/aw AW_DATA_DIR=/home/awman/.local/share/aw AW_HOME="'$prep'/home" AW_STATE_DIR="'$prep'/state" aw check -m "'$prep'/model-anthropic.toml"'; \
    su -s /bin/bash awman -c 'env -i HOME=/home/awman PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin LANG=C.UTF-8 AW_CACHE_DIR=/home/awman/.cache/aw AW_DATA_DIR=/home/awman/.local/share/aw AW_HOME="'$prep'/home" AW_STATE_DIR="'$prep'/state" aw check -m "'$prep'/model-openai.toml"'; \
    rm -rf "$prep"; trap - EXIT

USER awman
ENV HOME=/home/awman LANG=C.UTF-8 LC_ALL=C.UTF-8 \
    AW_CACHE_DIR=/home/awman/.cache/aw AW_DATA_DIR=/home/awman/.local/share/aw
WORKDIR /workspace
