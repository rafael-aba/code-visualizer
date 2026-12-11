// Package source understands GitHub links and fetches the code they point at.
package source

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"syscall"
	"time"
	"unicode"
)

// Link is what somebody pasted. At most one of Ref, Commit and Pull is set.
type Link struct {
	Owner, Repo string
	// Ref is everything after `/tree/`: a branch or tag, maybe followed by a path.
	Ref    string
	Commit string
	Pull   uint64
}

type Checkout struct {
	Owner  string `json:"owner"`
	Repo   string `json:"repo"`
	Ref    string `json:"ref"`
	Commit string `json:"commit"`
	Pull   *Pull  `json:"pull,omitempty"`
}

type Pull struct {
	Number uint64 `json:"number"`
	Title  string `json:"title"`
	// Base is the commit the pull request started from.
	Base string `json:"base"`
}

type Fetched struct {
	Checkout Checkout
	// Dir holds the code to chart.
	Dir string
	// Before is, for a pull request, the code before it.
	Before *Before
}

type Before struct {
	Dir string
	// Renames maps files the pull request moved: old path to new.
	Renames map[string]string
}

var (
	validName = regexp.MustCompile(`^[A-Za-z0-9_.][A-Za-z0-9_.-]*$`)
	validSHA  = regexp.MustCompile(`^[0-9A-Fa-f]{7,}$`)
)

// Parse reads a link.
func Parse(input string) (*Link, error) {
	s := strings.TrimSpace(input)
	if i := strings.IndexAny(s, "?#"); i >= 0 {
		s = s[:i]
	}
	for _, p := range []string{"https://", "http://", "www."} {
		s = strings.TrimPrefix(s, p)
	}
	path, ok := strings.CutPrefix(s, "github.com/")
	if !ok {
		return nil, errors.New("That is not a GitHub link. It should look like https://github.com/owner/repo")
	}
	parts := strings.SplitN(strings.Trim(path, "/"), "/", 4)
	if len(parts) > 1 {
		parts[1] = strings.TrimSuffix(parts[1], ".git")
	}
	if len(parts) < 2 || !validName.MatchString(parts[0]) || !validName.MatchString(parts[1]) ||
		strings.HasPrefix(parts[1], "..") {
		return nil, errors.New("That link is missing the repository. It should look like https://github.com/owner/repo")
	}
	l := &Link{Owner: parts[0], Repo: parts[1]}
	if len(parts) == 2 {
		return l, nil
	}
	arg := ""
	if len(parts) > 3 {
		arg = parts[3]
	}
	first, _, _ := strings.Cut(arg, "/")
	tag, isTag := strings.CutPrefix(arg, "tag/")
	switch kind := parts[2]; {
	case kind == "tree" && arg != "":
		l.Ref = arg
	case kind == "releases" && isTag:
		l.Ref = tag
	case kind == "commit" && arg != "":
		if !validSHA.MatchString(first) {
			return nil, fmt.Errorf("\"%s\" is not a commit.", first)
		}
		l.Commit = first
	case kind == "pull":
		n, err := strconv.ParseUint(first, 10, 64)
		if err != nil || n == 0 {
			return nil, errors.New("That pull request link has no number.")
		}
		l.Pull = n
	default:
		return nil, errors.New("Use a link to a repository, branch, tag, commit or pull request.")
	}
	bad := func(c rune) bool {
		return unicode.IsSpace(c) || unicode.IsControl(c) || strings.ContainsRune(`~^:?*[\`, c)
	}
	if strings.HasPrefix(l.Ref, "-") || strings.Contains(l.Ref, "..") || strings.ContainsFunc(l.Ref, bad) {
		return nil, fmt.Errorf("\"%s\" is not a valid branch or tag.", l.Ref)
	}
	return l, nil
}

func git(ctx context.Context, dir string, args ...string) (string, error) {
	// The repo is untrusted: no hooks, no local-file transport, no prompts,
	// none of the host's own git configuration.
	cmd := exec.CommandContext(ctx, "git", append([]string{
		"-c", "core.hooksPath=/dev/null",
		"-c", "core.symlinks=false",
		"-c", "protocol.allow=never", "-c", "protocol.https.allow=always",
	}, args...)...)
	cmd.Dir = dir
	cmd.Env = append(os.Environ(),
		"GIT_TERMINAL_PROMPT=0",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
		"GIT_LFS_SKIP_SMUDGE=1",
	)
	// When stopped, Git must take its helpers down with it.
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	cmd.Cancel = func() error { return syscall.Kill(-cmd.Process.Pid, syscall.SIGKILL) }
	var out, errs bytes.Buffer
	cmd.Stdout, cmd.Stderr = &out, &errs
	if err := cmd.Run(); err != nil {
		if errors.Is(err, exec.ErrNotFound) {
			return "", errors.New("git is not installed")
		}
		return "", errors.New(strings.TrimSpace(errs.String()))
	}
	return out.String(), nil
}

// Fetch downloads what a link points at into an empty directory.
func Fetch(ctx context.Context, l *Link, tmp string) (*Fetched, error) {
	url := fmt.Sprintf("https://github.com/%s/%s.git", l.Owner, l.Repo)
	dir := filepath.Join(tmp, "after")
	if err := os.Mkdir(dir, 0o755); err != nil {
		return nil, err
	}
	if l.Pull != 0 {
		return fetchPull(ctx, l, url, tmp, dir)
	}
	spec, shown := "HEAD", ""
	switch {
	case l.Commit != "":
		spec, shown = l.Commit, l.Commit[:7]
	case l.Ref != "":
		refs, err := git(ctx, dir, "ls-remote", "--heads", "--tags", url)
		if err != nil {
			return nil, explain(err, l)
		}
		spec = longestRef(refs, l.Ref)
		if spec == "" {
			return nil, fmt.Errorf("There is no branch or tag called \"%s\" in this repository.", l.Ref)
		}
		shown = shortRef(spec)
	}
	if _, err := git(ctx, dir, "init", "-q"); err != nil {
		return nil, err
	}
	if _, err := git(ctx, dir, "fetch", "-q", "--depth", "1", "--no-tags", url, spec); err != nil {
		return nil, explain(err, l)
	}
	if _, err := git(ctx, dir, "checkout", "-q", "FETCH_HEAD"); err != nil {
		return nil, err
	}
	commit, err := git(ctx, dir, "rev-parse", "HEAD")
	if err != nil {
		return nil, err
	}
	return &Fetched{
		Checkout: Checkout{Owner: l.Owner, Repo: l.Repo, Ref: shown, Commit: strings.TrimSpace(commit)},
		Dir:      dir,
	}, nil
}

func fetchPull(ctx context.Context, l *Link, url, tmp, dir string) (*Fetched, error) {
	type side struct {
		SHA string `json:"sha"`
	}
	var info struct {
		Title string `json:"title"`
		Base  side   `json:"base"`
		Head  side   `json:"head"`
	}
	api := fmt.Sprintf("https://api.github.com/repos/%s/%s", l.Owner, l.Repo)
	found, err := github(ctx, fmt.Sprintf("%s/pulls/%d", api, l.Pull), &info)
	if err != nil {
		return nil, err
	}
	if !found {
		return nil, fmt.Errorf("There is no public pull request #%d in %s/%s.", l.Pull, l.Owner, l.Repo)
	}
	// Where the pull request branched off, as GitHub's own diff does it. Without
	// this, work that landed on the base branch since would look undone. The
	// second page leaves out the file list, which can be enormous.
	var compare struct {
		MergeBase side `json:"merge_base_commit"`
	}
	base, head := info.Base.SHA, info.Head.SHA
	found, err = github(ctx, fmt.Sprintf("%s/compare/%s...%s?per_page=1&page=2", api, base, head), &compare)
	if err != nil {
		return nil, err
	}
	if found {
		base = compare.MergeBase.SHA
	}
	for _, sha := range []string{base, head} {
		if len(sha) < 40 || !validSHA.MatchString(sha) {
			return nil, errors.New("GitHub sent an unexpected answer for this pull request.")
		}
	}

	if _, err := git(ctx, dir, "init", "-q"); err != nil {
		return nil, err
	}
	if _, err := git(ctx, dir, "fetch", "-q", "--depth", "1", "--no-tags", url, base, head); err != nil {
		return nil, explain(err, l)
	}
	if _, err := git(ctx, dir, "checkout", "-q", head); err != nil {
		return nil, err
	}
	old := filepath.Join(tmp, "before")
	if _, err := git(ctx, dir, "worktree", "add", "-q", "--detach", old, base); err != nil {
		return nil, err
	}
	status, err := git(ctx, dir, "diff", "--no-ext-diff", "--name-status", "-z", "-M", "--diff-filter=R", base, head)
	if err != nil {
		return nil, err
	}
	return &Fetched{
		Checkout: Checkout{
			Owner: l.Owner, Repo: l.Repo, Commit: head,
			Pull: &Pull{Number: l.Pull, Title: info.Title, Base: base},
		},
		Dir:    dir,
		Before: &Before{Dir: old, Renames: renames(status)},
	}, nil
}

// renames reads `R100\0old\0new\0...` from `git diff --name-status -z`.
func renames(status string) map[string]string {
	out := map[string]string{}
	f := strings.Split(status, "\x00")
	for ; len(f) >= 3; f = f[3:] {
		if strings.HasPrefix(f[0], "R") {
			out[f[1]] = f[2]
		}
	}
	return out
}

// github asks GitHub's API. It reports whether there is such a thing.
func github(ctx context.Context, url string, into any) (bool, error) {
	ctx, cancel := context.WithTimeout(ctx, 30*time.Second)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		return false, err
	}
	req.Header.Set("Accept", "application/vnd.github+json")
	r, err := http.DefaultClient.Do(req)
	if err != nil {
		return false, errors.New("Could not reach GitHub. Check the server's internet connection.")
	}
	defer r.Body.Close()
	switch {
	case r.StatusCode == 200:
		if json.NewDecoder(r.Body).Decode(into) != nil {
			return false, errors.New("GitHub sent an unexpected answer.")
		}
		return true, nil
	case r.StatusCode == 404:
		return false, nil
	case (r.StatusCode == 403 || r.StatusCode == 429) && r.Header.Get("X-Ratelimit-Remaining") == "0":
		reset, _ := strconv.ParseInt(r.Header.Get("X-Ratelimit-Reset"), 10, 64)
		left := time.Until(time.Unix(reset, 0))
		minutes := max(int((left+time.Minute-1)/time.Minute), 1)
		unit := "minutes"
		if minutes == 1 {
			unit = "minute"
		}
		return false, fmt.Errorf("GitHub's hourly limit for pull request lookups is used up. Try again in %d %s.", minutes, unit)
	}
	return false, fmt.Errorf("GitHub refused the request (error %d). Try again later.", r.StatusCode)
}

func shortRef(ref string) string {
	return strings.TrimPrefix(strings.TrimPrefix(ref, "refs/heads/"), "refs/tags/")
}

// longestRef finds the ref a link means. Branch names may contain slashes, so
// `/tree/a/b/c` is ambiguous: take the longest prefix that is a real ref.
func longestRef(lsRemote, wanted string) string {
	best := ""
	for l := range strings.Lines(lsRemote) {
		_, ref, _ := strings.Cut(strings.TrimSpace(l), "\t")
		if ref == "" || strings.HasSuffix(ref, "^{}") {
			continue
		}
		short := shortRef(ref)
		if strings.HasPrefix(wanted+"/", short+"/") && (best == "" || len(short) >= len(shortRef(best))) {
			best = ref
		}
	}
	return best
}

func explain(err error, l *Link) error {
	m := err.Error()
	has := func(of ...string) bool {
		for _, s := range of {
			if strings.Contains(m, s) {
				return true
			}
		}
		return false
	}
	name := l.Owner + "/" + l.Repo
	switch {
	case has("could not read Username", "not found", "Authentication"):
		return fmt.Errorf("%s does not exist, or is private. Only public repositories can be charted.", name)
	case has("not our ref", "couldn't find remote ref"):
		return fmt.Errorf("%s has no such commit, or is empty.", name)
	case has("Could not resolve host", "unable to access"):
		return errors.New("Could not reach GitHub. Check the server's internet connection.")
	}
	return fmt.Errorf("Could not download %s: %s", name, m)
}
