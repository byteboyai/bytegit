//! 单个提交的结构化差异(逐文件 hunk、行号、增删统计、改名识别)与包含它的引用。

use std::path::{Path, PathBuf};

use crate::history::{path_of, system_time};
use crate::{BlobId, ChangeKind, CommitId, CommitSummary, GitError, Repo, Signature};

/// [`Repo::commit_diff`] 的上限。超限只影响是否给出行内容,文件清单始终完整。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DiffLimits {
    /// 任一侧超过这个字节数的文件不做差异([`DiffBody::TooLarge`],增删数记 0)。
    pub max_file_bytes: u64,
    /// 单个文件最多给出多少行,超过记 [`DiffBody::Deferred`](增删数仍准确)。
    pub max_lines_per_file: usize,
    /// 所有文件行文本的总字节预算,用完后的文件记 [`DiffBody::Deferred`]。
    pub max_total_bytes: usize,
    /// 单行超过这个字节数截断。
    pub max_line_bytes: usize,
    /// 只给这个文件(按新路径匹配)出行内容,用于按需展开;改名识别仍看整个提交。
    pub only: Option<PathBuf>,
}

impl Default for DiffLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 2 * 1024 * 1024,
            max_lines_per_file: 2_000,
            max_total_bytes: 2 * 1024 * 1024,
            max_line_bytes: 4_000,
            only: None,
        }
    }
}

impl DiffLimits {
    /// 只展开 `path` 一个文件。
    pub fn only(mut self, path: impl Into<PathBuf>) -> Self {
        self.only = Some(path.into());
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Added,
    Removed,
    /// "文件末尾没有换行"的提示行,两侧都没有行号。
    NoNewline,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    pub old_no: Option<u32>,
    pub new_no: Option<u32>,
    /// 不含行尾换行;非 UTF-8 字节按替换字符给出。
    pub text: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    /// `@@ -a,b +c,d @@ …` 整行,不含换行。
    pub header: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffBody {
    /// 空列表表示内容没变(纯改名、只改权限)或空文件。
    Hunks(Vec<Hunk>),
    Binary,
    TooLarge,
    /// 超过行数/总字节预算,或被 [`DiffLimits::only`] 排除;可用 `only` 单独取。
    Deferred,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    /// 新路径;删除时为旧路径。
    pub path: PathBuf,
    /// 改名前的路径。
    pub old_path: Option<PathBuf>,
    pub kind: ChangeKind,
    pub old_blob: Option<BlobId>,
    pub new_blob: Option<BlobId>,
    pub additions: usize,
    pub deletions: usize,
    pub body: DiffBody,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitDiff {
    /// 对比的父提交(第一父);根提交为 `None`,对比空树。
    pub parent: Option<CommitId>,
    pub files: Vec<FileDiff>,
    pub additions: usize,
    pub deletions: usize,
}

/// 包含某个提交的引用。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContainingRefs {
    /// 本地分支名,按名称排序。
    pub branches: Vec<String>,
    /// 标签名,按名称排序。
    pub tags: Vec<String>,
    /// 引用数超过上限,有的没有检查。
    pub truncated: bool,
}

impl Repo {
    /// 按 id 取一个提交的概要。
    pub fn commit_summary(&self, id: CommitId) -> Result<CommitSummary, GitError> {
        let commit = self.raw().find_commit(id.oid())?;
        let author = commit.author();
        Ok(CommitSummary {
            id,
            parents: commit.parent_ids().map(CommitId::from_oid).collect(),
            author: Signature {
                name: author.name().ok().map(str::to_string),
                email: author.email().ok().map(str::to_string),
            },
            time: system_time(commit.time().seconds()),
            summary: commit.summary().ok().flatten().unwrap_or("").to_string(),
            message: commit.message().ok().unwrap_or("").to_string(),
        })
    }

    /// `commit` 相对第一父(根提交相对空树)的结构化差异,带改名识别(不识别复制)。
    pub fn commit_diff(
        &self,
        commit: CommitId,
        limits: &DiffLimits,
    ) -> Result<CommitDiff, GitError> {
        let repo = self.raw();
        let commit = repo.find_commit(commit.oid())?;
        let new_tree = commit.tree()?;
        let parent = commit.parent(0).ok();
        let old_tree = parent.as_ref().map(git2::Commit::tree).transpose()?;
        let mut opts = git2::DiffOptions::new();
        opts.max_size(i64::try_from(limits.max_file_bytes).unwrap_or(i64::MAX));
        let mut diff =
            repo.diff_tree_to_tree(old_tree.as_ref(), Some(&new_tree), Some(&mut opts))?;
        let mut find = git2::DiffFindOptions::new();
        find.renames(true);
        diff.find_similar(Some(&mut find))?;

        let odb = repo.odb()?;
        let size = |id: git2::Oid| {
            (!id.is_zero())
                .then(|| odb.read_header(id).ok().map(|(len, _)| len as u64))
                .flatten()
        };
        let mut budget = limits.max_total_bytes;
        let mut out = CommitDiff {
            parent: parent.map(|p| CommitId::from_oid(p.id())),
            files: Vec::new(),
            additions: 0,
            deletions: 0,
        };
        for index in 0..diff.deltas().len() {
            let Some(delta) = diff.get_delta(index) else {
                continue;
            };
            let Some(kind) = ChangeKind::from_delta(delta.status()) else {
                continue;
            };
            let Some(path) = path_of(&delta) else {
                continue;
            };
            let (old_id, new_id) = (delta.old_file().id(), delta.new_file().id());
            let blob = |id: git2::Oid| (!id.is_zero()).then(|| BlobId::from_oid(id));
            let mut file = FileDiff {
                old_path: delta
                    .old_file()
                    .path()
                    .filter(|old| *old != path.as_path())
                    .map(Path::to_path_buf),
                path,
                kind,
                old_blob: blob(old_id),
                new_blob: blob(new_id),
                additions: 0,
                deletions: 0,
                body: DiffBody::TooLarge,
            };
            let too_large = [old_id, new_id]
                .into_iter()
                .filter_map(size)
                .any(|len| len > limits.max_file_bytes);
            if !too_large {
                let patch = git2::Patch::from_diff(&diff, index)?;
                match patch {
                    Some(patch) if !patch.delta().flags().is_binary() => {
                        let (_, additions, deletions) = patch.line_stats()?;
                        file.additions = additions;
                        file.deletions = deletions;
                        let wanted = limits.only.as_ref().is_none_or(|only| *only == file.path);
                        file.body = if wanted {
                            hunks(&patch, limits, &mut budget)?
                        } else {
                            DiffBody::Deferred
                        };
                    }
                    _ => file.body = DiffBody::Binary,
                }
            }
            out.additions += file.additions;
            out.deletions += file.deletions;
            out.files.push(file);
        }
        Ok(out)
    }

    /// 哪些本地分支与标签包含 `commit`。最多检查 `max_refs` 个引用。
    pub fn refs_containing(
        &self,
        commit: CommitId,
        max_refs: usize,
    ) -> Result<ContainingRefs, GitError> {
        let repo = self.raw();
        let target = repo.find_commit(commit.oid())?.id();
        let mut out = ContainingRefs::default();
        let mut checked = 0;
        for reference in repo.references()? {
            let reference = reference?;
            let Ok(name) = reference.name() else {
                continue;
            };
            let (tag, short) = if let Some(short) = name.strip_prefix("refs/heads/") {
                (false, short.to_string())
            } else if let Some(short) = name.strip_prefix("refs/tags/") {
                (true, short.to_string())
            } else {
                continue;
            };
            if checked == max_refs {
                out.truncated = true;
                break;
            }
            checked += 1;
            // 指向树或 blob 的标签没有"包含提交"一说。
            let Ok(tip) = reference.peel_to_commit() else {
                continue;
            };
            if tip.id() == target || repo.graph_descendant_of(tip.id(), target)? {
                if tag {
                    out.tags.push(short);
                } else {
                    out.branches.push(short);
                }
            }
        }
        out.branches.sort();
        out.tags.sort();
        Ok(out)
    }
}

/// 把一个文件的 patch 摊成 hunk;超过行数或总预算时整个文件记 `Deferred`
/// (不给半截内容),预算不扣。
fn hunks(
    patch: &git2::Patch<'_>,
    limits: &DiffLimits,
    budget: &mut usize,
) -> Result<DiffBody, GitError> {
    let mut out = Vec::new();
    let (mut lines_left, mut spent) = (limits.max_lines_per_file, 0usize);
    for h in 0..patch.num_hunks() {
        let (hunk, count) = patch.hunk(h)?;
        if count > lines_left {
            return Ok(DiffBody::Deferred);
        }
        lines_left -= count;
        let header = String::from_utf8_lossy(hunk.header())
            .trim_end_matches(['\r', '\n'])
            .to_string();
        let mut lines = Vec::with_capacity(count);
        for l in 0..count {
            let line = patch.line_in_hunk(h, l)?;
            let kind = match line.origin() {
                ' ' => LineKind::Context,
                '+' => LineKind::Added,
                '-' => LineKind::Removed,
                _ => LineKind::NoNewline,
            };
            let mut bytes = line.content();
            while let [rest @ .., b'\n' | b'\r'] = bytes {
                bytes = rest;
            }
            let truncated = bytes.len() > limits.max_line_bytes;
            let mut text =
                String::from_utf8_lossy(&bytes[..bytes.len().min(limits.max_line_bytes)])
                    .into_owned();
            if kind == LineKind::NoNewline {
                text = text.trim_start_matches(['\r', '\n']).to_string();
            }
            spent += text.len();
            if spent > *budget {
                return Ok(DiffBody::Deferred);
            }
            let no_newline = kind == LineKind::NoNewline;
            lines.push(DiffLine {
                kind,
                old_no: line.old_lineno().filter(|_| !no_newline),
                new_no: line.new_lineno().filter(|_| !no_newline),
                text,
                truncated,
            });
        }
        out.push(Hunk { header, lines });
    }
    *budget -= spent;
    Ok(DiffBody::Hunks(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempRepo;

    fn one(t: &TempRepo, c: CommitId, limits: &DiffLimits) -> FileDiff {
        let mut diff = t.open().commit_diff(c, limits).unwrap();
        assert_eq!(diff.files.len(), 1, "{diff:?}");
        diff.files.remove(0)
    }

    fn numbers(n: usize) -> String {
        (1..=n).map(|i| format!("line {i}\n")).collect()
    }

    #[test]
    fn hunks_carry_both_line_numbers_and_stats() {
        let t = TempRepo::new();
        let base = t.commit_file("a.txt", &numbers(10), "base");
        let c = t.commit_file("a.txt", &numbers(10).replace("line 5\n", "five\n"), "edit");
        let diff = t.open().commit_diff(c, &DiffLimits::default()).unwrap();
        assert_eq!(diff.parent, Some(base));
        assert_eq!((diff.additions, diff.deletions), (1, 1));
        let DiffBody::Hunks(h) = &diff.files[0].body else {
            panic!("{diff:?}");
        };
        assert!(
            h[0].header.starts_with("@@ -2,7 +2,7 @@"),
            "{}",
            h[0].header
        );
        let removed = h[0]
            .lines
            .iter()
            .find(|l| l.kind == LineKind::Removed)
            .unwrap();
        assert_eq!(
            (removed.old_no, removed.new_no, removed.text.as_str()),
            (Some(5), None, "line 5")
        );
        let added = h[0]
            .lines
            .iter()
            .find(|l| l.kind == LineKind::Added)
            .unwrap();
        assert_eq!(
            (added.old_no, added.new_no, added.text.as_str()),
            (None, Some(5), "five")
        );
    }

    #[test]
    fn root_commit_has_no_parent_and_adds_everything() {
        let t = TempRepo::new();
        let c = t.commit_file("文档/a.txt", "x", "root");
        let diff = t.open().commit_diff(c, &DiffLimits::default()).unwrap();
        assert_eq!(diff.parent, None);
        assert_eq!(diff.files[0].kind, ChangeKind::Added);
        assert_eq!(diff.files[0].path, PathBuf::from("文档/a.txt"));
        let DiffBody::Hunks(h) = &diff.files[0].body else {
            panic!("{diff:?}");
        };
        let tail = h[0].lines.last().unwrap();
        assert_eq!((tail.kind, tail.new_no), (LineKind::NoNewline, None));
    }

    #[test]
    fn a_rename_is_one_file_with_its_old_path() {
        let t = TempRepo::new();
        t.commit_file("old.txt", &numbers(20), "add");
        t.stage_remove("old.txt");
        t.write_untracked("new.txt", &numbers(20)).stage("new.txt");
        let c = t.commit_staged("rename");
        let file = one(&t, c, &DiffLimits::default());
        assert_eq!(file.kind, ChangeKind::Renamed);
        assert_eq!(file.path, PathBuf::from("new.txt"));
        assert_eq!(file.old_path, Some(PathBuf::from("old.txt")));
        assert_eq!(file.body, DiffBody::Hunks(Vec::new()));
    }

    #[test]
    fn binary_and_oversized_files_have_no_lines() {
        let t = TempRepo::new();
        let c = t.commit_bytes("b.bin", b"a\0b", "bin");
        assert_eq!(one(&t, c, &DiffLimits::default()).body, DiffBody::Binary);
        let c = t.commit_file("big.txt", &numbers(100), "big");
        let limits = DiffLimits {
            max_file_bytes: 16,
            ..DiffLimits::default()
        };
        assert_eq!(one(&t, c, &limits).body, DiffBody::TooLarge);
    }

    #[test]
    fn over_budget_files_are_deferred_but_counted_and_can_be_expanded() {
        let t = TempRepo::new();
        t.write_untracked("a.txt", &numbers(30)).stage("a.txt");
        t.write_untracked("b.txt", "small\n").stage("b.txt");
        let c = t.commit_staged("two files");
        for limits in [
            DiffLimits {
                max_lines_per_file: 10,
                ..DiffLimits::default()
            },
            DiffLimits {
                max_total_bytes: 40,
                ..DiffLimits::default()
            },
            DiffLimits::default().only("b.txt"),
        ] {
            let diff = t.open().commit_diff(c, &limits).unwrap();
            assert_eq!(diff.files[0].body, DiffBody::Deferred, "{limits:?}");
            assert_eq!(diff.files[0].additions, 30);
            assert!(
                matches!(diff.files[1].body, DiffBody::Hunks(_)),
                "{limits:?}"
            );
            assert_eq!(diff.additions, 31);
        }
        let diff = t
            .open()
            .commit_diff(c, &DiffLimits::default().only("a.txt"))
            .unwrap();
        assert!(matches!(diff.files[0].body, DiffBody::Hunks(_)));
    }

    #[test]
    fn long_lines_are_cut() {
        let t = TempRepo::new();
        let c = t.commit_file("a.txt", &format!("{}\n", "汉".repeat(50)), "long");
        let limits = DiffLimits {
            max_line_bytes: 10,
            ..DiffLimits::default()
        };
        let DiffBody::Hunks(h) = one(&t, c, &limits).body else {
            panic!();
        };
        assert!(h[0].lines[0].truncated);
        assert!(h[0].lines[0].text.starts_with("汉汉汉"));
    }

    #[test]
    fn a_merge_commit_is_compared_with_its_first_parent() {
        let t = TempRepo::new();
        t.commit_file("a.txt", "a\n", "base");
        t.branch("other").checkout("other");
        t.commit_file("b.txt", "b\n", "other adds b");
        t.checkout("main");
        let main = t.commit_file("c.txt", "c\n", "main adds c");
        let merge = t.merge_commit("other", "merge");
        let diff = t.open().commit_diff(merge, &DiffLimits::default()).unwrap();
        assert_eq!(diff.parent, Some(main));
        assert_eq!(diff.files.len(), 1);
        let summary = t.open().commit_summary(merge).unwrap();
        assert_eq!(summary.parents.len(), 2);
        assert_eq!(summary.summary, "merge");
    }

    #[test]
    fn refs_containing_lists_branches_and_tags_that_reach_the_commit() {
        let t = TempRepo::new();
        let base = t.commit_file("a.txt", "a\n", "base");
        t.branch("side");
        let tip = t.commit_file("a.txt", "b\n", "main only");
        let object = t.raw_repo().find_object(tip.oid(), None).unwrap();
        t.raw_repo().tag_lightweight("v1", &object, false).unwrap();
        let repo = t.open();
        let refs = repo.refs_containing(base, 100).unwrap();
        assert_eq!(refs.branches, ["main", "side"]);
        assert_eq!(refs.tags, ["v1"]);
        assert!(!refs.truncated);
        assert_eq!(repo.refs_containing(tip, 100).unwrap().branches, ["main"]);
        assert!(repo.refs_containing(base, 1).unwrap().truncated);
    }
}
