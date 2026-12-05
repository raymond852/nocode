//! WebFetch 预批站点（对齐原版 `webfetch-preapproved.ts`）：公开文档站免确认。

/// 整站预批的 hostname（精确匹配）。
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

/// 仅部分路径预批的站点。
const PREAPPROVED_PATH_PREFIXES: &[(&str, &[&str])] = &[
    ("wordpress.org", &["/documentation"]),
    ("huggingface.co", &["/docs"]),
    ("www.kaggle.com", &["/docs"]),
    ("vercel.com", &["/docs"]),
];

/// 路径里编码过的 `/`、`\`、`.`（含多重 `%25`）可绕过前缀判断，一律不预批。
fn has_encoded_separator(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut index = 0;
    while let Some(found) = lower[index..].find('%') {
        let mut cursor = index + found + 1;
        while lower[cursor..].starts_with("25") {
            cursor += 2;
        }
        if ["2f", "5c", "2e"]
            .iter()
            .any(|code| lower[cursor..].starts_with(code))
        {
            return true;
        }
        index += found + 1;
        if index >= bytes.len() {
            break;
        }
    }
    false
}

pub(super) fn is_preapproved_url(value: &str) -> bool {
    let Ok(url) = url::Url::parse(value) else {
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
    let path = url.path();
    if has_encoded_separator(path) {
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
    fn known_hosts_are_preapproved() {
        assert!(is_preapproved_url("https://doc.rust-lang.org/std/"));
        assert!(!is_preapproved_url(
            "https://evil.example.com/doc.rust-lang.org"
        ));
        assert!(!is_preapproved_url("not a url"));
    }

    #[test]
    fn path_prefixes_require_a_segment_boundary_and_no_encoded_separators() {
        assert!(is_preapproved_url("https://vercel.com/docs"));
        assert!(is_preapproved_url("https://vercel.com/docs/start"));
        assert!(!is_preapproved_url("https://vercel.com/docsx"));
        assert!(!is_preapproved_url("https://vercel.com/pricing"));
        assert!(!is_preapproved_url("https://vercel.com/docs/%2e%2e/admin"));
        assert!(!is_preapproved_url("https://vercel.com/docs/%252fadmin"));
    }
}
