//! Where Kubernetes manifests and Kustomize files name images.
use jdx_err::Result;
use yaml_edit::{AnchorRegistry, Document, YamlFile, YamlNode};

use super::docker::{Image, merged, scalar_image, scalar_span, split_image};

/// The lists of a pod that hold containers.
const CONTAINERS: [&str; 3] = ["containers", "ephemeralContainers", "initContainers"];

/// The images of the containers in `text`, when it holds Kubernetes objects.
pub(super) fn manifest_images(text: &str) -> Result<Vec<Image<'_>>> {
    // Most YAML files are something else, and need no parsing to tell.
    if !["apiVersion", "kind", "image"]
        .iter()
        .all(|key| text.contains(key))
    {
        return Ok(vec![]);
    }
    let mut images = vec![];
    for doc in YamlFile::parse(text).to_result()?.documents() {
        if doc.get_string("kind").is_none() || doc.get_string("apiVersion").is_none() {
            continue;
        }
        if let Some(object) = doc.as_mapping() {
            let anchors = AnchorRegistry::from_document(&doc);
            visit(text, &YamlNode::Mapping(object), &anchors, &mut images);
        }
    }
    images.sort_by_key(Image::start);
    // Containers can share one by an anchor.
    images.dedup_by_key(|image| image.start());
    Ok(images)
}

/// Finds the containers anywhere in `node`: a Deployment, a CronJob, a List
/// and a custom resource with a pod template each have them at another depth.
/// What an alias or a merge key supplies is found where it is written.
fn visit<'a>(
    text: &'a str,
    node: &YamlNode,
    anchors: &AnchorRegistry,
    images: &mut Vec<Image<'a>>,
) {
    if let Some(items) = node.as_sequence() {
        for item in items.values() {
            visit(text, &item, anchors, images);
        }
    }
    let Some(mapping) = node.as_mapping() else {
        return;
    };
    // One of these describes objects, and its `containers` are a schema.
    let kind = mapping.get("kind");
    let kind = kind.as_ref().and_then(|kind| kind.as_scalar());
    if kind.is_some_and(|kind| kind.as_string() == "CustomResourceDefinition") {
        return;
    }
    for (key, value) in mapping.keys().zip(mapping.values()) {
        let name = key.as_scalar().map(|key| key.as_string());
        if name.is_some_and(|name| CONTAINERS.contains(&name.as_str())) {
            let list = match value.as_alias() {
                Some(alias) => anchors.resolve_alias(alias).ok(),
                None => Some(value.clone()),
            };
            if let Some(containers) = list.as_ref().and_then(|list| list.as_sequence()) {
                let named = containers
                    .values()
                    .filter_map(|c| merged(c, anchors)?.get("image"));
                images.extend(named.filter_map(|image| scalar_image(text, &image)));
                continue;
            }
        }
        visit(text, &value, anchors, images);
    }
}

/// The images a Kustomize file sets a tag for.
pub(super) fn kustomization_images(text: &str) -> Result<Vec<Image<'_>>> {
    let file = YamlFile::parse(text).to_result()?;
    let entries = |doc: Document| doc.get("images").and_then(|i| i.as_sequence().cloned());
    let mut images: Vec<_> = file
        .documents()
        .filter_map(entries)
        .flat_map(|entries| entries.values().collect::<Vec<_>>())
        .filter_map(|entry| kustomize_image(text, &entry))
        .collect();
    images.sort_by_key(Image::start);
    Ok(images)
}

fn kustomize_image<'a>(text: &'a str, entry: &YamlNode) -> Option<Image<'a>> {
    let name = entry.get("newName").or_else(|| entry.get("name"))?;
    let name = name.as_scalar()?.as_string();
    let node = entry.get("newTag")?;
    let tag = scalar_span(text, &node)?;
    // Without quotes 1.9 is a number, which Kustomize refuses, and 1.10 would
    // be 1.1.
    if node.byte_range().start as usize == tag.start && text[tag.clone()].parse::<f64>().is_ok() {
        return None;
    }
    let digest = match entry.get("digest") {
        Some(node) => Some(scalar_span(text, &node)?),
        None => None,
    };
    split_image(text, &name, tag, digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn manifest(text: &str) -> Vec<String> {
        let images = manifest_images(text).unwrap();
        images.iter().map(|image| image.text.to_string()).collect()
    }

    #[test]
    fn containers_of_every_kind_of_object() {
        let input = r#"# header
apiVersion: apps/v1
kind: Deployment
metadata:
  annotations: {image: ignored:1}
spec:
  template:
    spec:
      initContainers:
        - name: wait
          image: 'busybox:1.36' # keep
      containers:
        - name: app
          env: [{name: image, value: "ignored:1"}]
          image: registry.k8s.io/pause:v3.9
        - {name: side, image: "quay.io/org/side:v1"}
        - {name: chosen, image: "${IMAGE}"}
---
apiVersion: batch/v1
kind: CronJob
spec: {jobTemplate: {spec: {template: {spec: {containers: [{image: alpine:3.20}]}}}}}
---
image: ignored:1
containers: [{image: ignored:1}]
---
apiVersion: v1
kind: List
items:
  - apiVersion: v1
    kind: Pod
    spec:
      containers:
      - image: redis:7.2
  - apiVersion: apiextensions.k8s.io/v1
    kind: CustomResourceDefinition
    spec: {containers: [{image: ignored:1}]}
---
apiVersion: apiextensions.k8s.io/v1
kind: CustomResourceDefinition
spec:
  containers: [{image: ignored:1}]
---
apiVersion: v1
kind: ConfigMap
data:
  pod.yaml: |
    containers:
      - image: ignored:1
"#;
        assert_eq!(
            manifest(input),
            [
                "busybox:1.36",
                "registry.k8s.io/pause:v3.9",
                "quay.io/org/side:v1",
                "alpine:3.20",
                "redis:7.2"
            ]
        );
    }

    #[test]
    fn images_written_outside_a_container() {
        let input = r#"apiVersion: example.com/v1
kind: App
spec:
  defaults: &base {image: 'redis:7.2', tty: true}
  tag: &img postgres:16
  list: &list [{image: alpine:3.20}]
  unused: {image: ignored:1}
  containers:
    - <<: *base
    - {<<: *base, name: again}
    - *base
    - {<<: *base, image: busybox:1.36}
    - image: *img
  initContainers: *list
"#;
        assert_eq!(
            manifest(input),
            ["redis:7.2", "postgres:16", "alpine:3.20", "busybox:1.36"]
        );
    }

    #[test]
    fn other_yaml_is_not_a_manifest() {
        assert!(manifest("services: {db: {image: postgres:16}}\n").is_empty());
        assert!(manifest("kind: x\nimage: y:1\ncontainers: [{image: z:1}]\n").is_empty());
        let template = "apiVersion: v1\nkind: Pod\nmetadata:\n{{ include \"x\" . | indent 2 }\nspec: {containers: [{image: a:1}]}\n";
        assert!(manifest_images(template).is_err());
        // One that is YAML anyway keeps the values it fills in.
        let quoted = "apiVersion: v1\nkind: Pod\nspec:\n  containers:\n    - image: \"{{ .Values.image }}:1.0\"\n    - image: busybox:1.36\n";
        assert_eq!(manifest(quoted), ["busybox:1.36"]);
    }

    #[test]
    fn kustomize_tags_and_digests() {
        let input = format!(
            "images:\n  - name: app # keep\n    newName: ghcr.io/org/app\n    newTag: 'v1'\n  - digest: {DIGEST}\n    name: nginx\n    newTag: \"1.27\"\n  - {{name: redis, newTag: 7.2.1@{DIGEST}}}\n  - name: number\n    newTag: 1.9\n  - name: untagged\n    digest: {DIGEST}\n  - name: renamed\n    newName: other\n"
        );
        let images = kustomization_images(&input).unwrap();
        let mut output = input.clone();
        for image in images.iter().rev() {
            image.replace(&mut output, "unused", "NEW", "DIGEST");
        }
        let names: Vec<_> = images
            .iter()
            .map(|image| image.reference.name.as_str())
            .collect();
        assert_eq!(names, ["ghcr.io/org/app", "nginx", "redis"]);
        assert_eq!(
            output,
            format!(
                "images:\n  - name: app # keep\n    newName: ghcr.io/org/app\n    newTag: 'NEW'\n  - digest: DIGEST\n    name: nginx\n    newTag: \"NEW\"\n  - {{name: redis, newTag: NEW@DIGEST}}\n  - name: number\n    newTag: 1.9\n  - name: untagged\n    digest: {DIGEST}\n  - name: renamed\n    newName: other\n"
            )
        );
    }
}
