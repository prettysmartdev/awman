FROM {{AWMAN_BASE_IMAGE}}
USER root
ENV HOME=/root PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:$PATH
SHELL ["/bin/bash", "-eo", "pipefail", "-c"]
ENTRYPOINT []
CMD ["/bin/bash"]
LABEL awman.agent="aw" awman.agent.cli.version="0.3.0"

# The archive and component digests are those of the published aw v0.3.0 release.
# The preparation lock is constructed from these reviewed component digests; aw check
# consumes it without updating tags. Never run aw update as part of this build.
RUN AW_VERSION=0.3.0; \
    case "$(uname -m)" in x86_64|amd64) AW_ARCH=x86_64; AW_SHA=32f7afb07d3d2cee43f3e378e7feeee254487ca97f8ab435d36c956223883c1e ;; aarch64|arm64) AW_ARCH=aarch64; AW_SHA=b2ab4dd0d483fe3e4ee63b459b3716902e1f9006ed36056ab1e64caee90d153e ;; *) echo "awman: aw ${AW_VERSION} has no Linux package for architecture '$(uname -m)' (supported: x86_64, aarch64)" >&2; exit 1 ;; esac; \
    PIN_driver_default=ee655110ebf1516cb9a08f2ad050624e9142edac470124dcd7996ac0dc43e31b; \
    PIN_input_stdin=040ccaa99b6d4094d75117544c1d04fe1b3756c81e5fdd60c871c56396436034; \
    PIN_context_basic=429c943f80e3c8d5df9c409b8cff3f8f19b4451c64529cd02254f279f2f991e6; \
    PIN_gate_ask=13eba97a7312b19fd1634cfacbea4cb2de5860e6d104b75b4c4cf51220687455; \
    PIN_output_cli=1bb525d38bf64876846f82fe8928ce8effe4dd7223942d009c636e95c1579be1; \
    PIN_model_anthropic=6f17385c65435579355c923afd22050fcddcb2ad77dbef4fa57d2c7c1f7d7e39; \
    PIN_model_openai=e3070d1636bfcabf802d88adb79afc33b37f8372550a64b6f47f8224bd885492; \
    PIN_tools_fs=c5d308c7878d814af7fe91f6d9ef07ad6289df70376ec51bf34d5b7f8a239ee6; \
    PIN_context_system=b014b24f5e7a84573d3ffcd20ec25ad8294aca53a055a41280d86a2f87145b42; \
    PIN_tools_manifest=39e2f1a11227188eb5be70aaab77439596ade19c344281ee9075b97c592b3d97; \
    PIN_tools_shell=97c1edc4cd73ef8d756ec257539216d4bcaf4e225ad827b5c6b63fcd85ca0ec8; \
    PIN_skills=4b92a8c52037130feb51ae5f5f0f497f9812e5bdc1e7e9c36c90caf1801bb1c0; \
    PIN_journal=d035142c681b419abbc561beff58258a9938daa0c756d3a0f0271fecc6d5a695; \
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
    validate_pin "component journal" "$PIN_journal"; \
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
      if true; then printf '\n[[hook]]\nname = "journal"\nsource = "aw:journal@0.3.0"\nsha256 = "%s"\n' "$PIN_journal" >> "$manifest"; printf '\n[[component]]\nhook = "journal"\nsource = "aw:journal@0.3.0"\nsha256 = "%s"\n' "$PIN_journal" >> "$lock"; printf '%s\n' 'config = { url = "http://127.0.0.1:7071" }' 'permissions = { http = ["127.0.0.1:7071"], schemes = ["http"] }' >> "$manifest"; fi; \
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
