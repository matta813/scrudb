#!/bin/bash
# Legt das Gitea-Release an (Release-Text aus den Conventional Commits, siehe release-notes.sh).
# Existiert der Tag noch nicht (Release von main aus), legt die API ihn am angegebenen Commit an.
#
# Aufruf: create-release.sh <tag> <commit>
# Umgebung: TOKEN (Gitea-Token der Action), API (https://git.scruzzi.com/api/v1/repos/<owner>/<repo>),
#           GITHUB_REPOSITORY (Name im Release-Titel und Image-Name)
set -euo pipefail

tag=${1:?Aufruf: create-release.sh <tag> <commit>}
commit=${2:?}
here=$(dirname "$0")
: "${TOKEN:?TOKEN fehlt}" "${API:?API fehlt}"
name=${GITHUB_REPOSITORY##*/}
image="git.scruzzi.com/$(printf '%s' "${GITHUB_REPOSITORY:-x/$name}" | tr '[:upper:]' '[:lower:]' | sed -E 's/-+/-/g')"

notes=$(bash "${here}/release-notes.sh" "$tag" "$commit")
text="${notes}

---

Container-Image: \`docker pull ${image}:${tag}\`"

body=$(python3 -c 'import json,sys; print(json.dumps({"tag_name": sys.argv[1], "target_commitish": sys.argv[2], "name": sys.argv[3] + " " + sys.argv[1], "body": sys.argv[4]}))' "$tag" "$commit" "$name" "$text")
resp=$(curl -fsS -X POST "$API/releases" -H "Authorization: token $TOKEN" -H "Content-Type: application/json" -d "$body")
id=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])' <<<"$resp")
echo "Release ${id} angelegt (${tag} auf ${commit:0:12})"
