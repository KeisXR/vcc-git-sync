// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Plain Japanese for the common reasons a sync fails. The Git text is kept
//! after [`DETAIL_MARK`], redacted, so nothing is lost. A missing git-lfs or
//! vrc-get is not handled here.

use crate::redact::redact;

/// What most likely went wrong, read from Git's output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureCause {
    /// Git asked for a user name or password and nothing answered.
    NoCredentials,
    /// The server refused the credentials (401/403).
    AuthRejected,
    /// The server answered that the repository does not exist (404).
    RepositoryMissing,
    /// The server could not be reached.
    Unreachable,
}

impl FailureCause {
    /// Stable key for notice de-duplication.
    pub fn key(self) -> &'static str {
        match self {
            FailureCause::NoCredentials => "auth-missing",
            FailureCause::AuthRejected => "auth-rejected",
            FailureCause::RepositoryMissing => "repository-missing",
            FailureCause::Unreachable => "offline-error",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            FailureCause::NoCredentials => "サインインが必要です",
            FailureCause::AuthRejected => "サーバーがトークンを受け付けません",
            FailureCause::RepositoryMissing => "同期先のリポジトリが見つかりません",
            FailureCause::Unreachable => "サーバーに届きません",
        }
    }

    pub fn summary(self) -> &'static str {
        match self {
            FailureCause::NoCredentials => {
                "トークンが登録されていません。アクセストークンの画面で登録するか、ブラウザでサインインしてください。変更はこのPCに残してあります。"
            }
            FailureCause::AuthRejected => {
                "トークンが無効か期限切れ、または権限が足りません（401/403）。アクセストークンの画面で登録し直すか、ブラウザでサインインし直してください。変更はこのPCに残してあります。"
            }
            FailureCause::RepositoryMissing => {
                "サーバーに同期先のリポジトリがありません（削除・移動されたか、見る権限がありません）。サーバーでリポジトリを確認してください。変更はこのPCに残してあります。"
            }
            FailureCause::Unreachable => {
                "変更はこのPCに残してあります。つながったら自動で送ります。"
            }
        }
    }

    /// The user has to do something; retrying alone will not fix it.
    pub fn needs_user(self) -> bool {
        !matches!(self, FailureCause::Unreachable)
    }
}

const NO_CREDENTIALS: &[&str] = &[
    "could not read username",
    "could not read password",
    "terminal prompts disabled",
    "git credentials for",
];

const AUTH_REJECTED: &[&str] = &[
    "authentication failed",
    "returned error: 401",
    "returned error: 403",
    "401 unauthorized",
    "403 forbidden",
    "authentication required",
    "authorization error",
    "invalid username or password",
    "invalid credentials",
    "bad credentials",
    // Git Credential Manager after an expired OAuth token (retried once first).
    "credentials are incorrect",
];

const REPOSITORY_MISSING: &[&str] = &["repository not found", "returned error: 404"];

const UNREACHABLE: &[&str] = &[
    "could not resolve host",
    "failed to connect",
    "connection refused",
    "connection timed out",
    "operation timed out",
    "network is unreachable",
    "no route to host",
    "couldn't connect to server",
    "could not connect to server",
    // Generic lines. They also follow the specific ones above, so they are
    // checked last.
    "could not read from remote",
    "unable to access",
];

/// Classifies Git (or Git LFS) output. `None` when nothing matches.
/// The more specific causes win over "unreachable": a 403 also says
/// "unable to access".
pub fn classify(raw: &str) -> Option<FailureCause> {
    let lower = raw.to_ascii_lowercase();
    let any = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle));
    if any(NO_CREDENTIALS) {
        Some(FailureCause::NoCredentials)
    } else if any(AUTH_REJECTED) {
        Some(FailureCause::AuthRejected)
    } else if any(REPOSITORY_MISSING)
        // Git over https: "fatal: repository 'https://…/x.git/' not found".
        || (lower.contains("repository '") && lower.contains("' not found"))
    {
        Some(FailureCause::RepositoryMissing)
    } else if any(UNREACHABLE) {
        Some(FailureCause::Unreachable)
    } else {
        None
    }
}

/// Separates the sentence from the Git output in a status or notice message.
pub const DETAIL_MARK: &str = "\n詳細: ";

/// `summary`, then the redacted Git output after [`DETAIL_MARK`].
pub fn with_detail(summary: &str, raw: &str) -> String {
    let detail = redact(raw.trim());
    if detail.is_empty() {
        summary.to_string()
    } else {
        format!("{summary}{DETAIL_MARK}{detail}")
    }
}

/// The sentence only, for an OS notification. The app keeps the detail.
pub fn without_detail(message: &str) -> &str {
    message
        .split_once(DETAIL_MARK)
        .map_or(message, |(summary, _)| summary)
}

/// Plain Japanese explanation and next step for one integrity finding
/// (DESIGN §8). Used by both the CLI and the resident app; the internal
/// `code: path` stays in [`DETAIL_MARK`] and JSON output.
pub fn integrity_message(code: &str, severity: &str, path: &str, detail: &str) -> String {
    let blocking = severity == "block";
    match code {
        "missing-meta" if blocking => format!(
            "{path} に .meta がありません。Unity でこのプロジェクトを開くと自動で作られます。開いて閉じたあと、もう一度同期します（送信は止めています）。"
        ),
        "missing-meta" => format!(
            "{path} に .meta がありません（すでに同期済みのファイルのため、送信は止めません）。Unity でこのプロジェクトを開くと自動で作られます。"
        ),
        "asset-deleted-meta-kept" => format!(
            "{path} の本体が消えて、.meta だけが残っています。Unity の外で消えたか、取り出しに失敗した可能性があります。ファイルを戻すか、Unity で開いて整理してからもう一度同期してください（送信は止めています）。"
        ),
        "project-version-missing" => format!(
            "{path} が見つかりません。Unity はこのファイルを消さないため、取り出しの失敗かフォルダの取り違えの可能性があります。フォルダの内容を確認してください（送信は止めています）。"
        ),
        "lfs-missing" => "git-lfs が見つからないため、大きなファイルを取り出せていない可能性があります。git-lfs をインストールして取り出し直してから同期してください（送信は止めています）。"
            .to_string(),
        "symlink" => format!(
            "{path} はシンボリックリンクのため同期できません。実体のファイルに置き換えるか、対象から外してください（送信は止めています）。"
        ),
        "reserved-name" => format!(
            "{path} は Windows で使えない名前か文字を含んでいます（CON・AUX・<>:\"|?*・末尾のピリオドや空白など）。名前を変えてからもう一度同期してください（送信は止めています）。"
        ),
        "case-collision" => format!(
            "大文字・小文字だけが違う名前があります（{path}）。Windows や macOS で上書きされるため、どちらかの名前を変えてからもう一度同期してください（送信は止めています）。"
        ),
        "unicode-collision" => format!(
            "濁点などの文字コードだけが違う同じ名前があります（{path}）。どちらかの名前を変えてからもう一度同期してください（送信は止めています）。"
        ),
        "not-unity" => format!(
            "Unity プロジェクトではありません（{path} がありません）。Unity プロジェクトのフォルダを選んでください。"
        ),
        "force-text" if blocking => {
            "Unity の Asset Serialization が Force Text になっていません。Unity の Project Settings → Editor で Force Text に変更し、保存して閉じてからやり直してください。"
                .to_string()
        }
        "force-text" => format!(
            "Unity の Force Text 設定を確認できませんでした（{path}）。Unity の Project Settings → Editor で Force Text になっているか確認してください。"
        ),
        "visible-meta" if blocking => {
            "Unity の Version Control が Visible Meta Files になっていません。Unity の Project Settings → Version Control で Visible Meta Files に変更し、保存して閉じてからやり直してください。"
                .to_string()
        }
        "visible-meta" => format!(
            "Unity の Visible Meta Files 設定を確認できませんでした（{path}）。Unity の Project Settings → Version Control で Visible Meta Files になっているか確認してください。"
        ),
        "orphan-meta" => format!(
            "{path} に対応する元のファイルがありません。不要であれば Unity で整理してください。"
        ),
        "large-file" => format!(
            "{path} は大きなファイルですが、Git LFS の対象になっていません。.gitattributes への追加を検討してください。"
        ),
        "nfd-name" => format!(
            "{path} は濁点などが分解された文字コード（NFD）の名前です。macOS では core.precomposeunicode=true の設定を確認してください。"
        ),
        "long-path" => format!(
            "{path} はパスが長すぎます（180文字を超えています）。Windows や Unity で開けなくなることがあるため、名前を短くしてください。"
        ),
        "gitattributes" => {
            ".gitattributes がありません。改行コードと Git LFS の設定を確認してください。"
                .to_string()
        }
        _ if !detail.is_empty() => format!("{path}（{detail}）"),
        _ => format!("{code}: {path}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_git_failures_are_told_apart() {
        let cases = [
            (
                "git exited 128: stderr: fatal: could not read Username for 'https://git.example.test': terminal prompts disabled",
                FailureCause::NoCredentials,
            ),
            (
                "git exited 128: remote: Unauthorized\nfatal: Authentication failed for 'https://git.example.test/alice/p.git/'",
                FailureCause::AuthRejected,
            ),
            (
                "fatal: unable to access 'https://git.example.test/alice/p.git/': The requested URL returned error: 403",
                FailureCause::AuthRejected,
            ),
            (
                "batch response: Authentication required: Authorization error: https://git.example.test/alice/p.git/info/lfs/objects/batch",
                FailureCause::AuthRejected,
            ),
            (
                "fatal: Credentials are incorrect or have expired",
                FailureCause::AuthRejected,
            ),
            (
                "remote: Not found.\nfatal: repository 'https://git.example.test/alice/gone.git/' not found",
                FailureCause::RepositoryMissing,
            ),
            (
                "fatal: unable to access 'https://git.example.test/alice/p.git/': The requested URL returned error: 404",
                FailureCause::RepositoryMissing,
            ),
            (
                "fatal: unable to access 'https://git.example.test/': Could not resolve host: git.example.test",
                FailureCause::Unreachable,
            ),
            (
                "fatal: '/tmp/remote.git' does not appear to be a git repository\nfatal: Could not read from remote repository.",
                FailureCause::Unreachable,
            ),
        ];
        for (raw, want) in cases {
            assert_eq!(classify(raw), Some(want), "{raw}");
        }
        assert_eq!(classify("refusing to merge unrelated histories"), None);
        // "repository not found" is the remote repo; a missing LFS object is not.
        assert_ne!(
            classify("batch response: Repository or object not found"),
            Some(FailureCause::RepositoryMissing)
        );
    }

    #[test]
    fn the_detail_is_kept_without_credentials() {
        let raw = "fatal: Authentication failed for 'https://alice:tok-secret-value@git.example.test/alice/p.git/'";
        let cause = classify(raw).unwrap();
        let message = with_detail(cause.summary(), raw);
        assert!(message.starts_with("トークンが無効か期限切れ"), "{message}");
        assert!(message.contains("Authentication failed"), "{message}");
        assert!(!message.contains("tok-secret-value"), "{message}");
        assert_eq!(without_detail(&message), cause.summary());
        assert_eq!(without_detail("同期済み"), "同期済み");
    }

    #[test]
    fn integrity_messages_cover_all_codes_in_plain_japanese() {
        let cases = [
            ("missing-meta", "block", "Assets/a.png", "Unity"),
            ("missing-meta", "warn", "Assets/a.png", "止めません"),
            (
                "asset-deleted-meta-kept",
                "block",
                "Assets/a.png",
                ".meta だけ",
            ),
            (
                "project-version-missing",
                "block",
                "ProjectSettings/ProjectVersion.txt",
                "見つかりません",
            ),
            ("lfs-missing", "block", ".gitattributes", "git-lfs"),
            ("symlink", "block", "Assets/link", "シンボリックリンク"),
            ("reserved-name", "block", "Assets/CON.txt", "Windows"),
            (
                "case-collision",
                "block",
                "Assets/A | Assets/a",
                "大文字・小文字",
            ),
            (
                "unicode-collision",
                "block",
                "Assets/が | Assets/か\u{3099}",
                "文字コード",
            ),
            (
                "not-unity",
                "block",
                "ProjectSettings/ProjectVersion.txt",
                "Unity プロジェクトではありません",
            ),
            (
                "force-text",
                "block",
                "ProjectSettings/EditorSettings.asset",
                "Force Text",
            ),
            (
                "force-text",
                "warn",
                "ProjectSettings/EditorSettings.asset",
                "Force Text",
            ),
            (
                "visible-meta",
                "block",
                "ProjectSettings/VersionControlSettings.asset",
                "Visible Meta Files",
            ),
            (
                "visible-meta",
                "warn",
                "ProjectSettings",
                "Visible Meta Files",
            ),
            (
                "orphan-meta",
                "warn",
                "Assets/a.png.meta",
                "元のファイルがありません",
            ),
            ("large-file", "warn", "Assets/big.bin", ".gitattributes"),
            ("nfd-name", "warn", "Assets/nfd", "NFD"),
            ("long-path", "warn", "Assets/long", "180文字"),
            ("gitattributes", "warn", ".gitattributes", ".gitattributes"),
        ];
        for (code, severity, path, needle) in cases {
            let msg = integrity_message(code, severity, path, "");
            assert!(msg.contains(needle), "{code}/{severity}: {msg}");
            assert!(!msg.starts_with("integrity:"), "{code}/{severity}: {msg}");
            assert!(!msg.starts_with(code), "{code}/{severity}: {msg}");
        }
    }
}
