# Pushes an image built for several platforms to a registry as one multi-arch
# image. See manifest in default.nix, which runs this.
#
#   push-image <repository> <version> <annotations> <archive>...
#
# The archives are assembled into an OCI layout with an index of them, which
# skopeo pushes whole. Nothing here needs local container storage or user
# namespaces, which buildah does and CI's runners keep getting in the way of.
#
# From the environment:
#   REGISTRY           where to push, ghcr.io unless set
#   REGISTRY_INSECURE  true for a registry without TLS, e.g. a local one
#   GITHUB_ACTOR, GITHUB_TOKEN
#                      log in with these when there's a token
#   VERSION            the version, for images that aren't given one
#   GITHUB_REF_NAME, GITHUB_REF_TYPE
#                      a branch is a tag too, and the default branch is latest
#   GITHUB_SHA         the commit, or HEAD's when unset
repository=$1 version=${2:-${VERSION:-}} annotations=$3
shift 3

registry=${REGISTRY:-ghcr.io}
tls_verify=true
if [ "${REGISTRY_INSECURE:-}" = true ]; then
  tls_verify=false
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
layout=$work/layout
auth=$work/auth.json
echo '{}' >"$auth"

tags=()
if [ -n "$version" ]; then
  # A release, e.g. v1.2.3, is tagged without the v, and is its minor and major
  # versions' newest too.
  if [[ $version =~ ^v?(([0-9]+)\.[0-9]+)\.[0-9]+$ ]]; then
    version=${version#v}
    tags+=("$version" "${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}")
  else
    tags+=("$version")
  fi
fi
if [ -n "${GITHUB_REF_NAME:-}" ] && [ "${GITHUB_REF_TYPE:-branch}" = branch ]; then
  # A pull request's is e.g. 27/merge, which isn't a tag.
  tags+=("${GITHUB_REF_NAME//[^A-Za-z0-9_.-]/-}")
  if [ "$GITHUB_REF_NAME" = "${DEFAULT_BRANCH:-main}" ]; then
    tags+=(latest)
  fi
fi
if [ ${#tags[@]} -eq 0 ]; then
  echo "nothing to tag $repository with: set VERSION or GITHUB_REF_NAME" >&2
  exit 1
fi

revision=${GITHUB_SHA:-$(git rev-parse HEAD)}
annotations=$(
  jq -c \
    --arg created "$(date --utc --iso-8601=seconds)" \
    --arg revision "$revision" \
    --arg version "$version" '
      . + {created: $created, revision: $revision}
        + (if $version == "" then {} else {version: $version} end)
      | with_entries(.key |= "org.opencontainers.image." + .)' <<<"$annotations"
)

number=0
for archive; do
  number=$((number + 1))
  echo "adding $archive" >&2
  skopeo copy --quiet "docker-archive:$archive" "oci:$layout:$number"
done

# Each image's platform is in its config.
blob() {
  echo "$layout/blobs/${1/://}"
}
descriptors=$(
  jq -c '.manifests[]' "$layout/index.json" | while read -r descriptor; do
    manifest=$(blob "$(jq -r .digest <<<"$descriptor")")
    config=$(blob "$(jq -r .config.digest "$manifest")")
    jq -c \
      --argjson platform "$(jq -c '{architecture, os} + (if .variant then {variant} else {} end)' "$config")" \
      --argjson annotations "$annotations" \
      '{mediaType, digest, size, platform: $platform, annotations: $annotations}' <<<"$descriptor"
  done | jq -cs .
)
platforms=$(jq -r '[.[].platform | "\(.os)/\(.architecture)"] | join(", ")' <<<"$descriptors")
if [ "$(jq 'length' <<<"$descriptors")" -ne $# ]; then
  echo "expected $# images in the layout, found: $platforms" >&2
  exit 1
fi

jq -cn --argjson manifests "$descriptors" --argjson annotations "$annotations" '{
  schemaVersion: 2,
  mediaType: "application/vnd.oci.image.index.v1+json",
  manifests: $manifests,
  annotations: $annotations
}' >"$work/index.json"
digest=sha256:$(sha256sum <"$work/index.json" | cut -d' ' -f1)
cp "$work/index.json" "$(blob "$digest")"
# The layout's own index now only names the multi-arch one.
jq -cn --arg digest "$digest" --argjson size "$(stat -c %s "$work/index.json")" '{
  schemaVersion: 2,
  manifests: [{
    mediaType: "application/vnd.oci.image.index.v1+json",
    digest: $digest,
    size: $size,
    annotations: {"org.opencontainers.image.ref.name": "index"}
  }]
}' >"$layout/index.json"

if [ -n "${GITHUB_TOKEN:-}" ]; then
  skopeo login --authfile "$auth" --tls-verify="$tls_verify" \
    --username "${GITHUB_ACTOR:?}" --password-stdin "${registry%%/*}" <<<"$GITHUB_TOKEN" >&2
fi

for tag in "${tags[@]}"; do
  image="$registry/$repository:$tag"
  skopeo copy --all --quiet --authfile "$auth" --dest-tls-verify="$tls_verify" \
    "oci:$layout:index" "docker://$image"
  # The registry has to answer with what was pushed, or the push didn't happen.
  pushed=sha256:$(
    skopeo inspect --raw --authfile "$auth" --tls-verify="$tls_verify" "docker://$image" |
      sha256sum | cut -d' ' -f1
  )
  if [ "$pushed" != "$digest" ]; then
    echo "$image is $pushed, not the $digest just pushed" >&2
    exit 1
  fi
  echo "pushed $image@$digest ($platforms)"
done
