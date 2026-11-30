use std::{collections::BTreeMap, sync::Arc};

use sha2::{Digest, Sha256};

use super::{Coordinate, Coverage, Data, Limits, Node, Payload, Surface, SurfaceError};
use crate::search::{ProviderOutcome, ProviderResult, SearchFeature, SearchRequestId, WebCoverage};

impl Surface {
    /// Indexes the ranked results, rich placements, and extraction issues in a
    /// captured provider response. The request ID binds references to this search.
    /// Returns an error for unavailable results or evidence exceeding Surface limits.
    /// This operation does not fetch destinations or additional provider pages.
    pub fn from_search_result(
        request: SearchRequestId,
        result: &ProviderResult,
    ) -> Result<Self, SurfaceError> {
        let ProviderOutcome::Results(page) = result.outcome() else {
            return Err(SurfaceError::Invalid(
                "provider has no captured results".into(),
            ));
        };
        #[cfg(feature = "browser")]
        let browser_observations = page.browser_observations();
        #[cfg(not(feature = "browser"))]
        let browser_observations: &[String] = &[];
        let metadata = serde_json::json!({
            "browser_observations": browser_observations,
            "request": request.to_string(),
            "provider": result.provider(),
            "coverage": page.coverage(),
            "attempts": result.attempts(),
        });
        let mut nodes = vec![search_node(
            "search_results",
            "Search results".into(),
            String::new(),
            &metadata,
            None,
        )?];
        let mut placements = Vec::new();
        for hit in page.hits() {
            let label = format!(
                "{}. {}",
                hit.organic_rank(),
                hit.title().unwrap_or_else(|| hit.url().as_str()),
            );
            let link = if hit.is_provider_link() {
                format!("Provider link: {}", hit.url().as_str())
            } else {
                hit.url().as_str().to_owned()
            };
            let preview = match hit.snippet() {
                Some(snippet) => format!("{link}\n{snippet}"),
                None => link,
            };
            placements.push((
                Some(hit.placement_index()),
                search_node("search_hit", label, preview, hit, Some(0))?,
            ));
        }
        for feature in page.features() {
            let (placement, label, preview) = match feature {
                SearchFeature::Answer {
                    placement_index,
                    text,
                    ..
                } => (*placement_index, "Provider answer", text.as_str()),
                SearchFeature::Sponsored {
                    placement_index, ..
                } => (*placement_index, "Sponsored result", ""),
                SearchFeature::ImageGallery {
                    placement_index, ..
                } => (*placement_index, "Image gallery", ""),
                SearchFeature::LocalPack {
                    placement_index, ..
                } => (*placement_index, "Local results", ""),
            };
            placements.push((
                Some(placement),
                search_node(
                    "search_feature",
                    label.into(),
                    preview.into(),
                    feature,
                    Some(0),
                )?,
            ));
        }
        for issue in page.issues() {
            let label = issue.placement_index.map_or_else(
                || "Search issue".into(),
                |placement| format!("Issue at placement {placement}"),
            );
            placements.push((
                issue.placement_index,
                search_node(
                    "search_issue",
                    label,
                    format!("{:?}", issue.kind),
                    issue,
                    Some(0),
                )?,
            ));
        }
        placements.sort_by_key(|(placement, node)| {
            (node.kind != "search_hit", placement.is_none(), *placement)
        });
        nodes.extend(placements.into_iter().map(|(_, node)| node));
        let overview: Vec<_> = (1..nodes.len()).collect();
        if let Some(root) = nodes.first_mut() {
            root.children.clone_from(&overview);
        }
        let mut digest = Sha256::new();
        let mut input_bytes = 0_usize;
        for node in &nodes {
            if let Payload::Literal(content) = &node.payload {
                digest.update(content.as_bytes());
                digest.update([0]);
                input_bytes = input_bytes.saturating_add(content.len());
            }
        }
        let limits = Limits::default();
        if nodes.len() > limits.nodes || input_bytes > limits.input_bytes {
            return Err(SurfaceError::Limit("search evidence"));
        }
        let complete = page.coverage().web() == WebCoverage::Complete;
        Ok(Self {
            data: Arc::new(Data {
                original: None,
                identity: format!("search-v1:{:x}", digest.finalize()),
                source: String::new(),
                input_bytes,
                representation: "application/json".into(),
                nodes,
                coverage: Coverage {
                    complete,
                    reason: (!complete).then(|| "organic search coverage is incomplete".into()),
                },
                overview,
                repeated: BTreeMap::new(),
                json: None,
                views: Vec::new(),
                #[cfg(any(feature = "browser", feature = "surface-images"))]
                image: None,
            }),
            response_bytes: None,
        })
    }
}

fn search_node(
    kind: &str,
    name: String,
    text: String,
    detail: &impl serde::Serialize,
    parent: Option<usize>,
) -> Result<Node, SurfaceError> {
    Ok(Node {
        kind: kind.into(),
        name,
        text,
        attrs: BTreeMap::new(),
        children: Vec::new(),
        parent,
        coordinate: Coordinate {
            kind: "search_placement".into(),
            value: String::new(),
        },
        payload: Payload::Literal(
            serde_json::to_string(detail)
                .map_err(|error| SurfaceError::Parse(error.to_string()))?,
        ),
    })
}
