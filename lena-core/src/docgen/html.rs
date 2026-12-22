// lena-core/src/docgen/html.rs

use crate::docgen::ir::DocGraph;
use anyhow::Result;
use minijinja::{Environment, context};
use std::fs;
use std::path::Path;

pub struct HtmlRenderer<'a> {
    graph: &'a DocGraph,
    env: Environment<'static>,
    custom_css: Option<String>,
}

impl<'a> HtmlRenderer<'a> {
    pub fn new(graph: &'a DocGraph, custom_css: Option<String>) -> Result<Self> {
        let mut env = Environment::new();

        // Register the badge mapping as a MiniJinja filter
        env.add_filter("badge_class", |kind: String| -> String {
            crate::docgen::ir::SymbolKind::from_kind_str(&kind)
                .badge_class()
                .to_string()
        });

        // Register the build_nav_tree filter for the sidebar navigation
        env.add_filter(
            "build_nav_tree",
            |modules_val: minijinja::Value| -> minijinja::Value {
                use serde_json::{Map, Value as JsonValue};

                let mut root = Map::new();

                if let Ok(iter) = modules_val.try_iter() {
                    for key in iter {
                        if key.as_str().is_some() {
                            let module = modules_val.get_item(&key).unwrap();
                            let path_str = module
                                .get_attr("path")
                                .unwrap()
                                .as_str()
                                .unwrap()
                                .to_string();

                            // Strip extension
                            let path_no_ext = std::path::Path::new(&path_str)
                                .with_extension("")
                                .to_string_lossy()
                                .to_string();

                            let segments: Vec<&str> = path_no_ext.split('/').collect();

                            let mut current_path = Vec::new();

                            for (i, segment) in segments.iter().enumerate() {
                                let is_file = i == segments.len() - 1;

                                // Walk from root to the current directory safely
                                let mut current = &mut root;
                                for p in &current_path {
                                    current = current.get_mut(*p).unwrap().as_object_mut().unwrap();
                                }

                                if is_file {
                                    let mut file_node = Map::new();
                                    file_node.insert(
                                        "_module".to_string(),
                                        serde_json::to_value(&module).unwrap(),
                                    );
                                    file_node.insert(
                                        "_name".to_string(),
                                        JsonValue::String(segment.to_string()),
                                    );
                                    current
                                        .insert(segment.to_string(), JsonValue::Object(file_node));
                                } else {
                                    if !current.contains_key(*segment) {
                                        current.insert(
                                            segment.to_string(),
                                            JsonValue::Object(Map::new()),
                                        );
                                    }
                                    current_path.push(*segment);
                                }
                            }
                        }
                    }
                }
                minijinja::Value::from_serialize(&root)
            },
        );

        env.add_template("base.html", include_str!("../../templates/base.html"))?;
        env.add_template(
            "single_page.html",
            include_str!("../../templates/single_page.html"),
        )?;
        env.add_template("module.html", include_str!("../../templates/module.html"))?;
        env.add_template("landing.html", include_str!("../../templates/landing.html"))?;
        Ok(Self {
            graph,
            env,
            custom_css,
        })
    }

    pub fn render_single_page(&self, out_dir: &Path) -> Result<()> {
        fs::create_dir_all(out_dir)?;

        let builtin_css = format!(
            "{}\n{}",
            include_str!("assets/layout.css"),
            include_str!("assets/themes.css")
        );

        // Rewrite search index links to be local anchors for single-page mode
        let mut sp_index = self.graph.search_index.clone();
        for entry in &mut sp_index {
            entry.href = format!("#{}", entry.name);
        }
        let search_index_json = serde_json::to_string(&sp_index)?;

        let tmpl = self.env.get_template("single_page.html")?;
        let rendered = tmpl.render(context! {
            project_name => self.graph.project_name,
            version => self.graph.version,
            languages => self.graph.languages,
            builtin_css => builtin_css,
            custom_css => self.custom_css.clone(),
            theme_js => include_str!("assets/theme.js"),
            search_js => include_str!("assets/search.js"),
            search_index_json => search_index_json,
        })?;

        fs::write(out_dir.join("single-page.html"), rendered)?;
        Ok(())
    }

    pub fn render_lena_book(&self, out_dir: &Path) -> Result<()> {
        fs::create_dir_all(out_dir.join("assets"))?;

        // 1. Write search index bundle as a JS file to bypass file:// CORS
        let search_json = serde_json::to_string(&self.graph.search_index)?;
        let search_js_payload = format!("window.SEARCH_INDEX = {};", search_json);
        fs::write(out_dir.join("assets/search_index.js"), search_js_payload)?;

        // 2. Write embedded static CSS and JS
        fs::write(
            out_dir.join("assets/layout.css"),
            include_str!("assets/layout.css"),
        )?;
        fs::write(
            out_dir.join("assets/themes.css"),
            include_str!("assets/themes.css"),
        )?;
        fs::write(
            out_dir.join("assets/theme.js"),
            include_str!("assets/theme.js"),
        )?;
        fs::write(
            out_dir.join("assets/search.js"),
            include_str!("assets/search.js"),
        )?;

        // 3. Render module pages
        for (lang_name, lang) in &self.graph.languages {
            for (pkg_name, pkg) in &lang.packages {
                let pkg_dir = out_dir.join(lang_name).join(pkg_name);
                fs::create_dir_all(&pkg_dir)?;

                for (mod_name, module) in &pkg.modules {
                    let page_file = pkg_dir.join(format!("{mod_name}.html"));

                    // Create intermediate directories if the module name contains slashes
                    if let Some(parent) = page_file.parent() {
                        fs::create_dir_all(parent)?;
                    }

                    let content = self.render_module_page(module, lang_name, pkg_name)?;
                    fs::write(page_file, content)?;
                }
            }
        }

        // 4. Render Index Landing Page
        self.render_landing_page(out_dir)?;

        Ok(())
    }

    fn render_module_page(
        &self,
        module: &crate::docgen::ir::DocModule,
        _lang: &str,
        _pkg: &str,
    ) -> Result<String> {
        // Dynamically calculate the relative path back to the root directory
        let slash_count = module
            .name
            .chars()
            .filter(|&c| c == '/' || c == '\\')
            .count();
        let root_rel = "../".repeat(2 + slash_count);

        let tmpl = self.env.get_template("module.html")?;
        let rendered = tmpl.render(context! {
            project_name => self.graph.project_name,
            version => self.graph.version,
            languages => self.graph.languages,
            module => module,
            page_title => module.name,
            root_rel => root_rel,
            custom_css => self.custom_css.clone(),
        })?;

        Ok(rendered)
    }

    fn render_landing_page(&self, out_dir: &Path) -> Result<()> {
        let tmpl = self.env.get_template("landing.html")?;
        let rendered = tmpl.render(context! {
            project_name => self.graph.project_name,
            version => self.graph.version,
            languages => self.graph.languages,
            page_title => "Overview",
            root_rel => "./",
            custom_css => self.custom_css.clone(),
        })?;

        fs::write(out_dir.join("index.html"), rendered)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docgen::ir::{DocLanguage, DocModule, DocPackage};
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    #[test]
    fn test_html_renderer_emission() {
        let mut modules = BTreeMap::new();
        modules.insert(
            "main".into(),
            DocModule {
                name: "main".into(),
                namespace: "main".into(),
                path: "src/main.rs".into(),
                docstring: None,
                symbols: vec![],
            },
        );

        let mut packages = BTreeMap::new();
        packages.insert(
            "crate".into(),
            DocPackage {
                name: "crate".into(),
                language: "Rust".into(),
                modules,
            },
        );

        let mut languages = BTreeMap::new();
        languages.insert(
            "Rust".into(),
            DocLanguage {
                name: "Rust".into(),
                packages,
            },
        );

        let graph = DocGraph {
            project_name: "Test".into(),
            version: "0.1".into(),
            languages,
            search_index: vec![],
        };

        // Initialize renderer with custom CSS
        let renderer =
            HtmlRenderer::new(&graph, Some("body { background: black; }".to_string())).unwrap();
        let dir = tempdir().unwrap();

        // 1. Test Multi-page build
        renderer.render_lena_book(dir.path()).unwrap();

        assert!(dir.path().join("index.html").exists());
        assert!(dir.path().join("assets/layout.css").exists());
        assert!(dir.path().join("assets/themes.css").exists());
        assert!(dir.path().join("assets/search_index.js").exists());
        assert!(dir.path().join("Rust/crate/main.html").exists());

        // Verify custom CSS injection in multi-page
        let index_content = fs::read_to_string(dir.path().join("index.html")).unwrap();
        assert!(index_content.contains("body { background: black; }"));

        // 2. Test Single-page build
        renderer.render_single_page(dir.path()).unwrap();
        assert!(dir.path().join("single-page.html").exists());

        // Verify custom CSS injection in single-page
        let single_page_content = fs::read_to_string(dir.path().join("single-page.html")).unwrap();
        assert!(single_page_content.contains("body { background: black; }"));
    }
}
