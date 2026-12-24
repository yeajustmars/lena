#!/usr/bin/env bash
# -------------------------------------------------------------------------------
# Leña Release script
#         Usage: ./release.sh <new-version>
#       Example: ./release.sh 0.2.0
#   Description: Automates the release process for Leña workspace crates and Go adapter.
# -------------------------------------------------------------------------------

# The exact order matters here! Dependencies must be published before dependents.
CRATES_TO_PUBLISH=(
    "lena-protocol"
    "lena-core"
    "lena"
    "lena-adapter-clojure"
    "lena-adapter-rust"
    "lena-adapter-treesitter"
)

LENA_LOGO=$(cat <<'EOF'
╷  ╭─╴╭╮╷╭─╮
│  ├╴ │╰┤├─┤
╰─╴╰─╴╵ ╵╵ ╵
EOF
)

BOLD='\033[1m'
BLUE='\033[0;34m'
RED='\033[0;31m'
GREEN='\033[0;32m'
ORANGE='\033[0;33m'
NC='\033[0m'

ERROR="${RED}[ERROR]${NC}"
WARN="${ORANGE}[WARN]${NC}"
INFO="${BLUE}[INFO]${NC}"
SUCCESS="${GREEN}[OK]${NC}"

echo -e "${BLUE}${LENA_LOGO}${NC}"

show_spinner() {
    local pid=$1
    local msg=$2
    local delay=0.1
    local spinstr='|/-\'

    tput civis 2>/dev/null || true
    trap "tput cnorm 2>/dev/null || true; echo; exit 1" INT TERM

    while kill -0 "$pid" 2>/dev/null; do
        local temp=${spinstr#?}
        printf "\r ${BLUE}[%c]${NC} %b" "$spinstr" "$msg"
        spinstr=$temp${spinstr%"$temp"}
        sleep "$delay"
    done

    printf "\r\033[K"
    tput cnorm 2>/dev/null || true
    trap - INT TERM
}

check_crates_io() {
    local crate_name=$1
    local version=$2
    curl -A "lena-release-script" -s -o /dev/null -w "%{http_code}" \
        "https://crates.io/api/v1/crates/${crate_name}/${version}" || echo "000"
}

run_with_retry() {
    local label=$1
    shift

    while true; do
        if "$@"; then
            return 0
        fi
        echo -e "\n$ERROR ${label} failed."
        read -p "Do you want to [R]etry, [S]kip, or [A]bort? (r/s/a): " -n 1 -r choice
        echo
        case "$choice" in
            [Rr]* ) echo -e "${INFO} Retrying ${label}..." ;;
            [Ss]* ) echo -e "${WARN} Skipping ${label}."; return 1 ;;
            * ) exit 1 ;;
        esac
    done
}

publish_crate() {
    local CRATE_NAME=$1
    local NEW_VERSION=$2
    local STEP=$3

    local existing_code
    existing_code=$(check_crates_io "$CRATE_NAME" "$NEW_VERSION")
    if [ "$existing_code" -eq 200 ]; then
        echo -e "\n${SUCCESS} ${STEP}. ${BLUE}${CRATE_NAME} v${NEW_VERSION}${NC} is already live on crates.io — skipping."
        return 0
    fi

    echo -e "\n$INFO ${STEP}. ${BOLD}${CRATE_NAME}:${NC} Dry run"
    run_with_retry "${CRATE_NAME} dry-run" cargo publish -p "$CRATE_NAME" --dry-run || true

    echo -e "$INFO ${STEP}. ${BOLD}${CRATE_NAME}:${NC} Publishing"
    if ! run_with_retry "${CRATE_NAME} publish" cargo publish -p "$CRATE_NAME"; then
        return 0
    fi

    echo -e "$INFO ${STEP}. ${BOLD}Waiting for '${CRATE_NAME}' on crates.io${NC}"
    local MAX_RETRIES=30

    while true; do
        for ((i=1; i<=MAX_RETRIES; i++)); do
            HTTP_CODE=$(check_crates_io "$CRATE_NAME" "$NEW_VERSION")
            if [ "$HTTP_CODE" -eq 200 ]; then
                echo -e "${SUCCESS} ${BLUE}${CRATE_NAME} v${NEW_VERSION}${NC} is live!"

                # Give the crates.io sparse index a brief moment to catch up with the API
                sleep 5

                echo -e "$INFO ${STEP}. ${BOLD}Syncing local Cargo registry${NC}"
                cargo update -p "$CRATE_NAME" 2>/dev/null \
                    || cargo search "$CRATE_NAME" --limit 1 >/dev/null 2>&1 \
                    || true
                return 0
            fi
            STATUS_MSG="Attempt ${BOLD}${i}/${MAX_RETRIES}${NC} | Status: ${RED}${HTTP_CODE} (Not found)${NC} | Waiting 10s..."
            sleep 10 &
            show_spinner $! "$STATUS_MSG"
        done

        echo -e "\n$ERROR Timed out waiting for crates.io to index ${CRATE_NAME}."
        read -p "Do you want to [K]eep waiting, [S]kip to next crate, or [A]bort? (k/s/a): " -n 1 -r choice
        echo
        case "$choice" in
            [Kk]* ) echo -e "${INFO} Resuming wait loop..." ;;
            [Ss]* ) echo -e "${WARN} Skipping wait check. Local registry may fail to sync."; return 0 ;;
            * ) exit 1 ;;
        esac
    done
}

#### ________________________________________________________ CONFIGURE RELEASE

script_dir=$(cd -- "$( dirname -- "${BASH_SOURCE[0]}" )" &> /dev/null && pwd)
cd "$script_dir"

set -euo pipefail

if [ "$#" -ne 1 ]; then
    echo -e "      ${BOLD}Usage:${NC} $0 <new-version>"
    echo -e "    ${BOLD}Example:${NC} $0 0.2.0"
    echo -e "\n$ERROR Missing required version argument."
    exit 1
fi

if [[ ! "$1" =~ ^(v)?[0-9]+\.[0-9]+\.[0-9]+(-.*)?$ ]]; then
    echo -e "$ERROR Version must be in the format X.Y.Z (e.g., 0.2.0)"
    exit 1
fi

if ! git diff --quiet || ! git diff --cached --quiet; then
    echo -e "$ERROR Git working directory is not clean. Commit or stash changes first."
    exit 1
fi

OLD_VERSION=$(awk -F'"' '/^version = "/ { print $2; exit }' Cargo.toml)
NEW_VERSION="${1#v}"
TAG="v$NEW_VERSION"
GO_TAG="lena-adapter-go/v$NEW_VERSION"
GO_VERSION_FILE="lena-adapter-go/src/VERSION"

MANIFESTS=("Cargo.toml")
for manifest in */Cargo.toml; do
    if [ -f "$manifest" ]; then
        MANIFESTS+=("$manifest")
    fi
done

RESUME_MODE=false
if [ "$OLD_VERSION" = "$NEW_VERSION" ] \
    && git rev-parse "$TAG" >/dev/null 2>&1 \
    && git rev-parse "$GO_TAG" >/dev/null 2>&1; then
    echo -e "${WARN} Version ${BLUE}${NEW_VERSION}${NC} is already bumped and tags ${BLUE}${TAG}${NC} & ${BLUE}${GO_TAG}${NC} already exist."
    RESUME_MSG=$(echo -e "${ORANGE}Resume publishing remaining crates for ${NEW_VERSION}?${NC}(${GREEN}y${NC}/${RED}n${NC}): ")
    read -p "$RESUME_MSG " -n 1 -r; echo
    [[ $REPLY =~ ^[Yy]$ ]] || exit 1
    RESUME_MODE=true
else
    if git rev-parse "$TAG" >/dev/null 2>&1; then
        echo -e "$ERROR Git tag '${TAG}' already exists."
        exit 1
    fi
    if git rev-parse "$GO_TAG" >/dev/null 2>&1; then
        echo -e "$ERROR Git tag '${GO_TAG}' already exists."
        exit 1
    fi

    echo -e "${INFO} Found the following:"
    echo -e "  ${BLUE}OLD_VERSION:${NC} $OLD_VERSION"
    echo -e "  ${BLUE}NEW_VERSION:${NC} $NEW_VERSION"
    echo -e "          ${BLUE}TAG:${NC} $TAG"
    echo -e "       ${BLUE}GO_TAG:${NC} $GO_TAG"

    CONFIG_MSG=$(echo -e "\n${ORANGE}Continue?${NC}(${GREEN}y${NC}/${RED}n${NC}): ")
    read -p "$CONFIG_MSG " -n 1 -r; echo; [[ $REPLY =~ ^[Yy]$ ]] || exit 1
fi

#### ________________________________________________________ START RELEASE

if [ "$RESUME_MODE" = false ]; then
    echo -e "\n${INFO} 0. ${BOLD}Starting release:${NC} ${BLUE}${NEW_VERSION}${NC}"

    echo -e "$INFO 1. ${BOLD}Cargo.toml manifests & Go VERSION:${NC} ${BLUE}${OLD_VERSION}${NC} --> ${BLUE}${NEW_VERSION}${NC}"
    sed -i.bak -e "s/^version = \".*\"/version = \"$NEW_VERSION\"/" Cargo.toml
    rm -f Cargo.toml.bak

    for manifest in "${MANIFESTS[@]}"; do
        for crate in "${CRATES_TO_PUBLISH[@]}"; do
            sed -i.bak -E \
                "s/^(${crate}[[:space:]]*=.*version[[:space:]]*=[[:space:]]*\")[^\"]+(\".*)$/\1$NEW_VERSION\2/" \
                "$manifest"
            rm -f "${manifest}.bak"
        done
    done

    printf '%s\n' "$NEW_VERSION" > "$GO_VERSION_FILE"

    echo -e "$INFO 2. ${BOLD}Cargo.lock, Rust feature matrices & Go adapter verification:${NC}"
    if ! cargo check --workspace --no-default-features --quiet \
        || ! cargo check --workspace --all-features --quiet \
        || ! (cd lena-adapter-go && go test -race ./...); then
        echo -e "$ERROR Workspace or Go adapter verification failed; rolling back version changes."
        git checkout -- "${MANIFESTS[@]}" Cargo.lock "$GO_VERSION_FILE" 2>/dev/null || true
        exit 1
    fi

    echo -e "$INFO 3. ${BOLD}Committing version bump${NC}"
    git add "${MANIFESTS[@]}" Cargo.lock "$GO_VERSION_FILE"
    git commit -m "chore: bump version to $NEW_VERSION"

    echo -e "$INFO 4. ${BOLD}Creating tags $TAG and $GO_TAG${NC}"
    git tag "$TAG"
    git tag "$GO_TAG"

    echo -e "$INFO 5. ${BOLD}Pushing to GitHub (Triggering CI/CD)${NC}"
    CURRENT_BRANCH=$(git rev-parse --abbrev-ref HEAD)
    git push origin "$CURRENT_BRANCH"
    git push origin "$TAG"
    git push origin "$GO_TAG"
else
    echo -e "\n${INFO} Resuming crates.io publish for ${BLUE}${NEW_VERSION}${NC} (skipping steps 1-5)"
fi

# --- PUBLISH CRATES ---
STEP_NUM=6
for crate in "${CRATES_TO_PUBLISH[@]}"; do
    publish_crate "$crate" "$NEW_VERSION" "$STEP_NUM"
    STEP_NUM=$((STEP_NUM + 1))
done

echo -e "\n${SUCCESS} Successfully deployed and published version $NEW_VERSION!"
