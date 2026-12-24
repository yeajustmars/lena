// lena-adapter-go/src/main_test.go

package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"go/token"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"sync"
	"testing"
)

var (
	moduleDatomRe = regexp.MustCompile(`\[:db/add\s+\d+\s+:symbol/module\s+"([^"]*)"\]`)
	forbiddenExts = []string{
		".rs", ".go", ".clj", ".cljs", ".cljc", ".py", ".js",
		".jsx", ".ts", ".tsx", ".java", ".php", ".rb", ".sh",
	}
)

func getFixturePath(file string) string {
	cwd, err := os.Getwd()
	if err != nil {
		panic(err)
	}
	return filepath.Join(cwd, "..", "tests", "fixtures", "go", file)
}

func countDbAdds(facts []string) int {
	count := 0
	for _, f := range facts {
		count += strings.Count(f, "[:db/add")
	}
	return count
}

func hasForbiddenModuleExt(moduleVal string) bool {
	for _, ext := range forbiddenExts {
		if strings.HasSuffix(moduleVal, ext) {
			return true
		}
	}
	return false
}

func TestGoEdgeCasesParse(t *testing.T) {
	fset := token.NewFileSet()
	facts, err := RunTwoPass(fset, []string{getFixturePath("edge_cases.go")})
	if err != nil {
		t.Fatalf("Failed to extract facts: %v", err)
	}
	if len(facts) == 0 || countDbAdds(facts) == 0 {
		t.Fatal("Expected facts to be extracted, got 0")
	}
}

func TestGoModuleEntityCreation(t *testing.T) {
	fset := token.NewFileSet()
	facts, err := RunTwoPass(fset, []string{getFixturePath("edge_cases.go")})
	if err != nil {
		t.Fatalf("RunTwoPass failed: %v", err)
	}

	moduleFound := false
	for _, f := range facts {
		// Module FQSN should be go:edgecases, no file extensions!
		if strings.Contains(f, ":type/module") && strings.Contains(f, "go:edgecases") {
			moduleFound = true
			break
		}
	}
	if !moduleFound {
		t.Error("Expected logical module entity for edgecases")
	}
}

func TestGoDecomposedAttributes(t *testing.T) {
	fset := token.NewFileSet()
	facts, err := RunTwoPass(fset, []string{getFixturePath("edge_cases.go")})
	if err != nil {
		t.Fatalf("RunTwoPass failed: %v", err)
	}

	output := strings.Join(facts, "\n")

	if !strings.Contains(output, ":symbol/container \"MyStruct\"") {
		t.Error("Failed to extract container struct name")
	}
	if !strings.Contains(output, ":symbol/module \"edgecases\"") {
		t.Error("Failed to extract module name")
	}
	if !strings.Contains(output, ":symbol/name \"PointerReceiver\"") {
		t.Error("Failed to extract atomic function name")
	}
	if !strings.Contains(output, ":lang/go") {
		t.Error("Missing standardized :lang/go language tag")
	}
}

func TestGoExternalStubEmission(t *testing.T) {
	fset := token.NewFileSet()
	facts, err := RunTwoPass(fset, []string{getFixturePath("edge_cases.go")})
	if err != nil {
		t.Fatalf("RunTwoPass failed: %v", err)
	}

	output := strings.Join(facts, "\n")

	// Check for fmt.Println external stub
	if !strings.Contains(output, ":symbol/external true") {
		t.Error("Failed to emit external stubs")
	}
	if !strings.Contains(output, ":symbol/fqsn \"go:fmt/Println\"") {
		t.Error("Missing specific external stub FQSN")
	}
}

func TestGoHashIdMasking(t *testing.T) {
	fset := token.NewFileSet()
	facts, err := RunTwoPass(fset, []string{getFixturePath("edge_cases.go")})
	if err != nil {
		t.Fatalf("RunTwoPass failed: %v", err)
	}
	if len(facts) == 0 {
		t.Fatal("Expected non-empty facts from edge_cases.go")
	}

	for _, f := range facts {
		parts := strings.Split(f, " ")
		for i, part := range parts {
			if part == "[:db/add" && i+1 < len(parts) {
				idStr := parts[i+1]
				id, parseErr := strconv.ParseUint(idStr, 10, 64)
				if parseErr == nil {
					if id == 0 || id > StableIDMask {
						t.Errorf("Hash ID %d falls outside 62-bit STABLE_ID_MASK (1..=%d)", id, StableIDMask)
					}
				}
			}
		}
	}
}

func TestGoAdapterVersion(t *testing.T) {
	raw, err := os.ReadFile("VERSION")
	if err != nil {
		t.Fatalf("Failed to read VERSION file from disk: %v", err)
	}
	expected := strings.TrimSpace(string(raw))
	if AdapterVersion != expected {
		t.Errorf("Expected AdapterVersion %q (from VERSION), got %q", expected, AdapterVersion)
	}

	semverRe := regexp.MustCompile(`^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$`)
	if !semverRe.MatchString(AdapterVersion) {
		t.Errorf("AdapterVersion %q is not valid X.Y.Z semver", AdapterVersion)
	}
}

func TestGoModuleNoExtension(t *testing.T) {
	// Self-check that our datom extractor catches a bad :symbol/module extension.
	badSample := `[[:db/add 1 :symbol/module "edge_cases.go"] [:db/add 1 :location/file "edge_cases.go"]]`
	badMatches := moduleDatomRe.FindAllStringSubmatch(badSample, -1)
	if len(badMatches) != 1 || !hasForbiddenModuleExt(badMatches[0][1]) {
		t.Fatal("moduleDatomRe self-check failed to detect forbidden extension")
	}

	fset := token.NewFileSet()
	facts, err := RunTwoPass(fset, []string{getFixturePath("edge_cases.go")})
	if err != nil {
		t.Fatalf("RunTwoPass failed: %v", err)
	}

	sawModuleAttr := false
	for _, f := range facts {
		for _, match := range moduleDatomRe.FindAllStringSubmatch(f, -1) {
			sawModuleAttr = true
			if match[1] == "" {
				t.Errorf("Empty :symbol/module in fact: %s", f)
			}
			if hasForbiddenModuleExt(match[1]) {
				t.Errorf("Found file extension in :symbol/module %q: %s", match[1], f)
			}
		}
	}
	if !sawModuleAttr {
		t.Fatal("Expected at least one :symbol/module datom in edge_cases.go output")
	}
}

func TestGoGinRealWorldExtraction(t *testing.T) {
	ginDir := filepath.Join(getFixturePath("gin"), "gin", "1.9.1")
	files, err := collectGoFiles(ginDir)
	if err != nil {
		t.Fatalf("Failed to discover Go fixture files in %s: %v", ginDir, err)
	}
	if len(files) == 0 {
		t.Fatalf("Expected Gin v1.9.1 fixture .go files in %s, found 0", ginDir)
	}

	var stdoutBuf lockedBuffer
	var stderrBuf lockedBuffer
	emitter := NewSidecarEmitter(&stderrBuf)
	writer := NewEdnWriterWithSink(&stdoutBuf, 64*1024, 16*1024, 16)

	if err := runParallelPipeline(files, nil, 0, 0, 4, emitter, writer); err != nil {
		t.Fatalf("runParallelPipeline failed on Gin v1.9.1 fixture: %v", err)
	}

	output := stdoutBuf.String()
	lines := strings.Split(strings.TrimSpace(output), "\n")
	if len(lines) <= 100 {
		t.Fatalf("Expected >100 ND-EDN lines from Gin v1.9.1 fixture, got %d", len(lines))
	}

	requiredSubstrings := []string{
		`:symbol/fqsn "go:gin"`,
		`:symbol/fqsn "go:gin/New"`,
		`:symbol/fqsn "go:gin/Engine.Use"`,
		`:symbol/fqsn "go:gin/Engine.Run"`,
		`:symbol/fqsn "go:gin/Engine.ServeHTTP"`,
		`:symbol/container "Engine"`,
		`:type/call-site`,
	}
	for _, req := range requiredSubstrings {
		if !strings.Contains(output, req) {
			t.Errorf("Missing expected Gin fixture fact %s", req)
		}
	}

	// Every internal (non-external) :symbol/module datom across Gin must also be extension-free
	for _, line := range lines {
		if strings.HasPrefix(line, fileDonePrefix) || strings.Contains(line, ":symbol/external true") {
			continue
		}
		for _, match := range moduleDatomRe.FindAllStringSubmatch(line, -1) {
			if hasForbiddenModuleExt(match[1]) {
				t.Errorf("Found file extension in Gin :symbol/module %q: %s", match[1], line)
			}
		}
	}
}

func TestGoFnv1a62BitParityWithRust(t *testing.T) {
	// Exact IETF FNV-1a 64-bit vectors masked with STABLE_ID_MASK (0x3FFFFFFFFFFFFFFF),
	// matching lena_protocol::id::stable_entity_id in Rust bit-for-bit.
	if got, want := hashId(""), uint64(0x0bf29ce484222325); got != want {
		t.Errorf("hashId(\"\") = 0x%x, want 0x%x", got, want)
	}
	if got, want := hashId("a"), uint64(0x2f63dc4c8601ec8c); got != want {
		t.Errorf("hashId(\"a\") = 0x%x, want 0x%x", got, want)
	}
	if got, want := hashId("foobar"), uint64(0x05944171f73967e8); got != want {
		t.Errorf("hashId(\"foobar\") = 0x%x, want 0x%x", got, want)
	}

	base := callSiteId("src/lib.rs", 10, 5, 0, "rust:a::caller", "rust:b::callee")
	same := callSiteId("src/lib.rs", 10, 5, 0, "rust:a::caller", "rust:b::callee")
	if base != same {
		t.Fatalf("callSiteId is not deterministic: %d vs %d", base, same)
	}
	if base == 0 || base > StableIDMask {
		t.Fatalf("callSiteId %d outside 62-bit STABLE_ID_MASK", base)
	}

	variants := []uint64{
		base,
		callSiteId("src/lib.rs", 10, 5, 1, "rust:a::caller", "rust:b::callee"),
		callSiteId("src/lib.rs", 11, 5, 0, "rust:a::caller", "rust:b::callee"),
		callSiteId("src/lib.rs", 10, 6, 0, "rust:a::caller", "rust:b::callee"),
		callSiteId("src/other.rs", 10, 5, 0, "rust:a::caller", "rust:b::callee"),
		callSiteId("src/lib.rs", 10, 5, 0, "rust:a::other", "rust:b::callee"),
		callSiteId("src/lib.rs", 10, 5, 0, "rust:a::caller", "rust:b::other"),
	}
	seen := make(map[uint64]bool, len(variants))
	for _, v := range variants {
		if seen[v] {
			t.Fatalf("unexpected collision in callSiteId variants: %d", v)
		}
		seen[v] = true
	}
}

type lockedBuffer struct {
	mu  sync.Mutex
	buf bytes.Buffer
}

func (l *lockedBuffer) Write(p []byte) (int, error) {
	l.mu.Lock()
	defer l.mu.Unlock()
	return l.buf.Write(p)
}

func (l *lockedBuffer) String() string {
	l.mu.Lock()
	defer l.mu.Unlock()
	return l.buf.String()
}

func TestGoParallelPipelineSeededSymbolsAndFraming(t *testing.T) {
	tmpDir := t.TempDir()
	pkgDir := filepath.Join(tmpDir, "svc")
	if err := os.MkdirAll(pkgDir, 0o755); err != nil {
		t.Fatalf("MkdirAll failed: %v", err)
	}

	var files []ManifestFile
	for i := 0; i < 8; i++ {
		rel := fmt.Sprintf("svc/worker_%d.go", i)
		full := filepath.Join(tmpDir, filepath.FromSlash(rel))
		src := fmt.Sprintf(`package svc

import (
	"fmt"
	"github.com/demo/app/shared"
)

// Handle%d processes item %d.
func Handle%d() {
	shared.SeededHelper()
	fmt.Println(%d)
}
`, i, i, i, i)
		if err := os.WriteFile(full, []byte(src), 0o644); err != nil {
			t.Fatalf("WriteFile failed: %v", err)
		}
		files = append(files, ManifestFile{
			Path:    full,
			RelPath: rel,
			Bytes:   uint64(len(src)),
		})
	}

	seeded := []SeededSymbol{
		{
			Fqsn:   "go:github.com/demo/app/shared/SeededHelper",
			Name:   "SeededHelper",
			Module: "github.com/demo/app/shared",
		},
	}

	runWithThreads := func(threads int) (string, string) {
		var stdoutBuf lockedBuffer
		var stderrBuf lockedBuffer
		emitter := NewSidecarEmitterWithThrottle(&stderrBuf, 0, 1)
		// Small 256-byte worker threshold forces frequent concurrent chunk flushes under -race.
		writer := NewEdnWriterWithSink(&stdoutBuf, 4096, 256, 16)

		if err := runParallelPipeline(files, seeded, 3, 2, threads, emitter, writer); err != nil {
			t.Fatalf("runParallelPipeline(%d) failed: %v", threads, err)
		}
		return stdoutBuf.String(), stderrBuf.String()
	}

	out1, _ := runWithThreads(1)
	out4, stderr4 := runWithThreads(4)

	// Seeded internal package call must NOT emit an external stub
	if strings.Contains(out4, `:symbol/fqsn "go:github.com/demo/app/shared/SeededHelper"`) {
		t.Error("seeded internal Go symbol should not be emitted as an external stub")
	}
	// External stdlib fmt.Println MUST emit an external stub
	if !strings.Contains(out4, `:symbol/fqsn "go:fmt/Println"`) {
		t.Error("expected external stub for go:fmt/Println")
	}

	// Deterministic unique line set across 1-goroutine and 4-goroutine runs
	uniqueSorted := func(s string) []string {
		rawLines := strings.Split(strings.TrimSpace(s), "\n")
		set := make(map[string]bool, len(rawLines))
		for _, l := range rawLines {
			if l != "" {
				set[l] = true
			}
		}
		sorted := make([]string, 0, len(set))
		for l := range set {
			sorted = append(sorted, l)
		}
		sort.Strings(sorted)
		return sorted
	}

	set1 := uniqueSorted(out1)
	set4 := uniqueSorted(out4)
	if len(set1) != len(set4) {
		t.Fatalf("line set size mismatch between 1 and 4 goroutines: %d vs %d", len(set1), len(set4))
	}
	for i := range set1 {
		if set1[i] != set4[i] {
			t.Fatalf("line mismatch at %d:\n  1-thread: %s\n  4-thread: %s", i, set1[i], set4[i])
		}
	}

	// Verify zero stdout line interleaving and causal external-stub ordering before first FILE_DONE
	lines := strings.Split(strings.TrimSpace(out4), "\n")
	firstStubIdx := -1
	firstDoneIdx := -1
	doneCount := 0

	for idx, line := range lines {
		if strings.HasPrefix(line, fileDonePrefix) {
			if firstDoneIdx == -1 {
				firstDoneIdx = idx
			}
			doneCount++
			var marker FileDoneMarker
			if err := json.Unmarshal([]byte(strings.TrimPrefix(line, fileDonePrefix)), &marker); err != nil {
				t.Fatalf("corrupted FILE_DONE JSON line %q: %v", line, err)
			}
		} else {
			if !strings.HasPrefix(line, "[[:db/add ") || !strings.HasSuffix(line, "]]") {
				t.Fatalf("interleaved or malformed ND-EDN line: %s", line)
			}
			if firstStubIdx == -1 && strings.Contains(line, `:symbol/fqsn "go:fmt/Println"`) {
				firstStubIdx = idx
			}
		}
	}

	if doneCount != len(files) {
		t.Errorf("expected %d FILE_DONE markers, got %d", len(files), doneCount)
	}
	if firstStubIdx == -1 || firstDoneIdx == -1 || firstStubIdx >= firstDoneIdx {
		t.Errorf("expected external stub (idx=%d) before first FILE_DONE (idx=%d)", firstStubIdx, firstDoneIdx)
	}

	// Verify sidecar @PROG: lines parse cleanly and end with "done"
	progLines := strings.Split(strings.TrimSpace(stderr4), "\n")
	sawDone := false
	for _, pl := range progLines {
		if !strings.HasPrefix(pl, sideProgPrefix) {
			t.Fatalf("unexpected stderr line: %s", pl)
		}
		var ev ProgressEvent
		if err := json.Unmarshal([]byte(strings.TrimPrefix(pl, sideProgPrefix)), &ev); err != nil {
			t.Fatalf("malformed @PROG JSON %q: %v", pl, err)
		}
		if ev.Status == "done" {
			sawDone = true
		}
	}
	if !sawDone {
		t.Error("expected final @PROG done event")
	}
}
