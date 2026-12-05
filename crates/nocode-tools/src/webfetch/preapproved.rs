//! 免审批的文档站。对应原 `tool/webfetch-preapproved.ts`。

use std::sync::OnceLock;

use regex::RegexBuilder;
use url::Url;

const PREAPPROVED_HOSTS: &[&str] = &[
    "modelcontextprotocol.io",
    "agentskills.io",
    "docs.python.org",
    "en.cppreference.com",
    "docs.oracle.com",
    "learn.microsoft.com",
    "developer.mozilla.org",
    "go.dev",
    "pkg.go.dev",
    "www.php.net",
    "docs.swift.org",
    "kotlinlang.org",
    "ruby-doc.org",
    "doc.rust-lang.org",
    "www.typescriptlang.org",
    "react.dev",
    "angular.io",
    "vuejs.org",
    "nextjs.org",
    "expressjs.com",
    "nodejs.org",
    "bun.sh",
    "jquery.com",
    "getbootstrap.com",
    "tailwindcss.com",
    "d3js.org",
    "threejs.org",
    "redux.js.org",
    "webpack.js.org",
    "jestjs.io",
    "reactrouter.com",
    "docs.djangoproject.com",
    "flask.palletsprojects.com",
    "fastapi.tiangolo.com",
    "pandas.pydata.org",
    "numpy.org",
    "www.tensorflow.org",
    "pytorch.org",
    "scikit-learn.org",
    "matplotlib.org",
    "requests.readthedocs.io",
    "jupyter.org",
    "laravel.com",
    "symfony.com",
    "docs.spring.io",
    "hibernate.org",
    "tomcat.apache.org",
    "gradle.org",
    "maven.apache.org",
    "asp.net",
    "dotnet.microsoft.com",
    "blazor.net",
    "reactnative.dev",
    "docs.flutter.dev",
    "developer.apple.com",
    "developer.android.com",
    "keras.io",
    "spark.apache.org",
    "www.mongodb.com",
    "redis.io",
    "www.postgresql.org",
    "dev.mysql.com",
    "www.sqlite.org",
    "graphql.org",
    "prisma.io",
    "docs.getdbt.com",
    "docs.aws.amazon.com",
    "cloud.google.com",
    "kubernetes.io",
    "www.docker.com",
    "www.terraform.io",
    "www.ansible.com",
    "docs.stripe.com",
    "docs.netlify.com",
    "devcenter.heroku.com",
    "cypress.io",
    "selenium.dev",
    "docs.unity.com",
    "docs.unrealengine.com",
    "git-scm.com",
    "nginx.org",
    "httpd.apache.org",
];

const PREAPPROVED_PATH_PREFIXES: &[(&str, &[&str])] = &[
    ("wordpress.org", &["/documentation"]),
    ("huggingface.co", &["/docs"]),
    ("www.kaggle.com", &["/docs"]),
    ("vercel.com", &["/docs"]),
];

pub fn is_preapproved_url(value: &str) -> bool {
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    if PREAPPROVED_HOSTS.contains(&host) {
        return true;
    }
    let Some((_, prefixes)) = PREAPPROVED_PATH_PREFIXES.iter().find(|(h, _)| *h == host) else {
        return false;
    };
    // 编码过的 `/ \ .` 能绕过前缀判断
    static ENCODED_SEPARATOR: OnceLock<regex::Regex> = OnceLock::new();
    let encoded = ENCODED_SEPARATOR.get_or_init(|| {
        RegexBuilder::new(r"%(25)*(2f|5c|2e)")
            .case_insensitive(true)
            .build()
            .expect("静态正则")
    });
    let path = url.path();
    if encoded.is_match(path) {
        return false;
    }
    prefixes
        .iter()
        .any(|prefix| path == *prefix || path.starts_with(&format!("{prefix}/")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_hosts_pass_on_any_path() {
        assert!(is_preapproved_url("https://doc.rust-lang.org/std/"));
        assert!(is_preapproved_url("https://react.dev/"));
        assert!(!is_preapproved_url(
            "https://evil.example.com/doc.rust-lang.org"
        ));
        assert!(!is_preapproved_url("not a url"));
    }

    #[test]
    fn path_prefix_hosts_need_the_prefix() {
        assert!(is_preapproved_url("https://huggingface.co/docs"));
        assert!(is_preapproved_url(
            "https://huggingface.co/docs/transformers"
        ));
        assert!(!is_preapproved_url("https://huggingface.co/docsfoo"));
        assert!(!is_preapproved_url("https://huggingface.co/models"));
    }

    #[test]
    fn encoded_separators_do_not_slip_through() {
        assert!(!is_preapproved_url("https://vercel.com/docs/%2e%2e/secret"));
        assert!(!is_preapproved_url(
            "https://vercel.com/docs/%252e%252e/secret"
        ));
    }

    #[test]
    fn the_table_matches_the_original_size() {
        assert_eq!(PREAPPROVED_HOSTS.len(), 82);
        assert_eq!(PREAPPROVED_PATH_PREFIXES.len(), 4);
    }
}
