// lena-adapter-go/src/main.go

package main

import (
	"bufio"
	"bytes"
	_ "embed"
	"encoding/binary"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"go/ast"
	"go/parser"
	"go/printer"
	"go/scanner"
	"go/token"
	"hash/fnv"
	"io"
	"os"
	"path/filepath"
	"runtime"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

//go:embed VERSION
var rawVersion string

// AdapterVersion is embedded at compile time from lena-adapter-go/src/VERSION.
var AdapterVersion = strings.TrimSpace(rawVersion)

const (
	// StableIDMask partitions the 62-bit deterministic FNV-1a entity ID space (bit 63 = 0, bit 62 = 0),
	// matching lena_protocol::id::STABLE_ID_MASK bit-for-bit.
	StableIDMask uint64 = 0x3FFFFFFFFFFFFFFF

	sidecarProtocolVersion = 2
	sideProgPrefix         = "@PROG:"
	sideDiagPrefix         = "@DIAG:"
	fileDonePrefix         = ";@FILE_DONE:"

	defaultStdoutBufCapacity    = 256 * 1024
	defaultWorkerFlushThreshold = 64 * 1024
	defaultChannelBound         = 32
	defaultThrottleInterval     = 75 * time.Millisecond
	defaultThrottleFileStride   = 64
)

// ProgressEvent mirrors lena_protocol::sidecar::ProgressEvent (Sidecar Protocol v2).
type ProgressEvent struct {
	V               *uint32 `json:"v,omitempty"`
	Status          string  `json:"status"`
	Total           *uint64 `json:"total,omitempty"`
	TotalBytes      *uint64 `json:"total_bytes,omitempty"`
	Done            *uint64 `json:"done,omitempty"`
	BytesDone       *uint64 `json:"bytes_done,omitempty"`
	Failed          *uint64 `json:"failed,omitempty"`
	Skipped         *uint64 `json:"skipped,omitempty"`
	Facts           *uint64 `json:"facts,omitempty"`
	File            *string `json:"file,omitempty"`
	FilesDiscovered *uint64 `json:"files_discovered,omitempty"`
	FilesParsed     *uint64 `json:"files_parsed,omitempty"`
	FilesFailed     *uint64 `json:"files_failed,omitempty"`
	FilesSkipped    *uint64 `json:"files_skipped,omitempty"`
	FactsEmitted    *uint64 `json:"facts_emitted,omitempty"`
	DiscoverMs      *uint64 `json:"discover_ms,omitempty"`
	ParseMs         *uint64 `json:"parse_ms,omitempty"`
	EmitMs          *uint64 `json:"emit_ms,omitempty"`
}

func u32Ptr(v uint32) *uint32 { return &v }
func u64Ptr(v uint64) *uint64 { return &v }
func strPtr(s string) *string { return &s }

func newProgressEvent(status string) ProgressEvent {
	return ProgressEvent{
		V:      u32Ptr(sidecarProtocolVersion),
		Status: status,
	}
}

// DiagnosticEvent mirrors lena_protocol::sidecar::DiagnosticEvent.
type DiagnosticEvent struct {
	V        *uint32 `json:"v,omitempty"`
	Level    string  `json:"level"`
	File     string  `json:"file"`
	Line     int     `json:"line"`
	Col      int     `json:"col"`
	Symbol   string  `json:"symbol"`
	Category string  `json:"category"`
	Message  string  `json:"message"`
}

// FileDoneMarker mirrors lena_protocol::sidecar::FileDoneMarker.
type FileDoneMarker struct {
	File    string `json:"file"`
	RelPath string `json:"rel_path"`
	Bytes   uint64 `json:"bytes"`
	Facts   uint64 `json:"facts"`
}

// ManifestFile mirrors lena_protocol::manifest::ManifestFile.
type ManifestFile struct {
	Path        string `json:"path"`
	RelPath     string `json:"rel_path"`
	Bytes       uint64 `json:"bytes"`
	ContentHash string `json:"content_hash"`
}

// SeededSymbol mirrors lena_protocol::manifest::SeededSymbol.
type SeededSymbol struct {
	Fqsn   string `json:"fqsn"`
	Name   string `json:"name"`
	Module string `json:"module"`
}

// AdapterManifest mirrors lena_protocol::manifest::AdapterManifest.
type AdapterManifest struct {
	Version               uint32         `json:"version"`
	Adapter               string         `json:"adapter"`
	TargetDir             string         `json:"target_dir"`
	Files                 []ManifestFile `json:"files"`
	TotalBytes            uint64         `json:"total_bytes"`
	TotalDiscoveredFiles  int            `json:"total_discovered_files"`
	SkippedUnchangedFiles int            `json:"skipped_unchanged_files"`
	SeededSymbols         []SeededSymbol `json:"seeded_symbols"`
}

func readAdapterManifest(path string) (*AdapterManifest, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer f.Close()

	reader := bufio.NewReaderSize(f, 64*1024)
	var manifest AdapterManifest
	if err := json.NewDecoder(reader).Decode(&manifest); err != nil {
		return nil, err
	}
	return &manifest, nil
}

// SidecarEmitter serializes @PROG: and @DIAG: writes behind a mutex with monotonic clamping and throttling.
type SidecarEmitter struct {
	mu                 sync.Mutex
	sink               io.Writer
	lastStatus         string
	hasLastEmit        bool
	lastEmitAt         time.Time
	lastEmittedDone    uint64
	highWaterDone      uint64
	highWaterBytes     uint64
	throttleInterval   time.Duration
	throttleFileStride uint64
}

func NewSidecarEmitter(sink io.Writer) *SidecarEmitter {
	return NewSidecarEmitterWithThrottle(sink, defaultThrottleInterval, defaultThrottleFileStride)
}

func NewSidecarEmitterWithThrottle(sink io.Writer, interval time.Duration, stride uint64) *SidecarEmitter {
	if stride == 0 {
		stride = 1
	}
	return &SidecarEmitter{
		sink:               sink,
		throttleInterval:   interval,
		throttleFileStride: stride,
	}
}

func (e *SidecarEmitter) EmitProgress(ev ProgressEvent) {
	if e == nil || e.sink == nil {
		return
	}
	e.mu.Lock()
	defer e.mu.Unlock()

	phaseChanged := e.lastStatus != ev.Status
	if phaseChanged {
		e.highWaterDone = 0
		e.highWaterBytes = 0
		e.lastEmittedDone = 0
	}

	if ev.Status == "parsing" || ev.Status == "emitting" {
		if ev.Done != nil {
			if !phaseChanged && *ev.Done < e.highWaterDone {
				return
			}
			e.highWaterDone = *ev.Done
		}
		if ev.BytesDone != nil {
			clamped := *ev.BytesDone
			if clamped < e.highWaterBytes {
				clamped = e.highWaterBytes
			}
			e.highWaterBytes = clamped
			ev.BytesDone = u64Ptr(clamped)
		}
	}

	isComplete := ev.Done != nil && ev.Total != nil && *ev.Total > 0 && *ev.Done >= *ev.Total
	isImmediate := phaseChanged || isComplete ||
		ev.Status == "discovering" || ev.Status == "init" || ev.Status == "done"

	now := time.Now()
	if !isImmediate {
		timeOk := !e.hasLastEmit || now.Sub(e.lastEmitAt) >= e.throttleInterval
		strideOk := ev.Done != nil && *ev.Done >= e.lastEmittedDone &&
			(*ev.Done-e.lastEmittedDone) >= e.throttleFileStride
		if !timeOk && !strideOk {
			return
		}
	}

	e.lastStatus = ev.Status
	e.lastEmitAt = now
	e.hasLastEmit = true
	if ev.Done != nil {
		e.lastEmittedDone = *ev.Done
	}

	payload, err := json.Marshal(ev)
	if err != nil {
		return
	}
	line := make([]byte, 0, len(sideProgPrefix)+len(payload)+1)
	line = append(line, sideProgPrefix...)
	line = append(line, payload...)
	line = append(line, '\n')
	_, _ = e.sink.Write(line)
}

func (e *SidecarEmitter) EmitDiag(level, file string, line, col int, symbol, category, message string) {
	if e == nil || e.sink == nil {
		return
	}
	ev := DiagnosticEvent{
		V:        u32Ptr(sidecarProtocolVersion),
		Level:    level,
		File:     file,
		Line:     line,
		Col:      col,
		Symbol:   symbol,
		Category: category,
		Message:  message,
	}
	payload, err := json.Marshal(ev)
	if err != nil {
		return
	}
	buf := make([]byte, 0, len(sideDiagPrefix)+len(payload)+1)
	buf = append(buf, sideDiagPrefix...)
	buf = append(buf, payload...)
	buf = append(buf, '\n')

	e.mu.Lock()
	_, _ = e.sink.Write(buf)
	e.mu.Unlock()
}

type AtomicPhaseTracker struct {
	emitter    *SidecarEmitter
	status     string
	totalFiles uint64
	totalBytes uint64
	done       atomic.Uint64
	bytesDone  atomic.Uint64
	failed     atomic.Uint64
	skipped    atomic.Uint64
	facts      atomic.Uint64
}

func NewAtomicPhaseTracker(emitter *SidecarEmitter, status string, totalFiles, totalBytes uint64) *AtomicPhaseTracker {
	return &AtomicPhaseTracker{
		emitter:    emitter,
		status:     status,
		totalFiles: totalFiles,
		totalBytes: totalBytes,
	}
}

func (t *AtomicPhaseTracker) RecordFile(file string, bytes, facts uint64) {
	done := t.done.Add(1)
	bytesDone := t.bytesDone.Add(bytes)
	totalFacts := t.facts.Add(facts)
	failed := t.failed.Load()
	skipped := t.skipped.Load()

	ev := newProgressEvent(t.status)
	ev.Total = u64Ptr(t.totalFiles)
	ev.TotalBytes = u64Ptr(t.totalBytes)
	ev.Done = u64Ptr(done)
	ev.BytesDone = u64Ptr(bytesDone)
	ev.Failed = u64Ptr(failed)
	ev.Skipped = u64Ptr(skipped)
	ev.Facts = u64Ptr(totalFacts)
	if file != "" {
		ev.File = strPtr(file)
	}
	t.emitter.EmitProgress(ev)
}

func (t *AtomicPhaseTracker) RecordFailure(file string, bytes uint64) {
	done := t.done.Add(1)
	failed := t.failed.Add(1)
	bytesDone := t.bytesDone.Add(bytes)
	skipped := t.skipped.Load()
	totalFacts := t.facts.Load()

	ev := newProgressEvent(t.status)
	ev.Total = u64Ptr(t.totalFiles)
	ev.TotalBytes = u64Ptr(t.totalBytes)
	ev.Done = u64Ptr(done)
	ev.BytesDone = u64Ptr(bytesDone)
	ev.Failed = u64Ptr(failed)
	ev.Skipped = u64Ptr(skipped)
	ev.Facts = u64Ptr(totalFacts)
	if file != "" {
		ev.File = strPtr(file)
	}
	t.emitter.EmitProgress(ev)
}

// WriterStats mirrors lena_protocol::writer::WriterStats.
type WriterStats struct {
	LinesWritten  uint64
	BytesWritten  uint64
	ChunksFlushed uint64
}

type writeChunk struct {
	data  []byte
	lines uint64
}

type writerOutcome struct {
	stats WriterStats
	err   error
}

// EdnWriter owns a single dedicated writer goroutine draining a bounded channel into a 256 KiB bufio.Writer.
type EdnWriter struct {
	ch             chan writeChunk
	doneCh         chan writerOutcome
	flushThreshold int
	closeOnce      sync.Once
	finalOutcome   writerOutcome
}

func NewEdnWriterStdout() *EdnWriter {
	return NewEdnWriterWithSink(os.Stdout, defaultStdoutBufCapacity, defaultWorkerFlushThreshold, defaultChannelBound)
}

func NewEdnWriterWithSink(sink io.Writer, bufCapacity, flushThreshold, channelBound int) *EdnWriter {
	if bufCapacity < 1 {
		bufCapacity = 1
	}
	if flushThreshold < 1 {
		flushThreshold = 1
	}
	if channelBound < 1 {
		channelBound = 1
	}

	ch := make(chan writeChunk, channelBound)
	doneCh := make(chan writerOutcome, 1)

	go func() {
		bw := bufio.NewWriterSize(sink, bufCapacity)
		var stats WriterStats
		var writeErr error

		for chunk := range ch {
			if writeErr != nil || len(chunk.data) == 0 {
				continue
			}
			n, err := bw.Write(chunk.data)
			stats.BytesWritten += uint64(n)
			if err != nil {
				writeErr = err
				continue
			}
			stats.LinesWritten += chunk.lines
			stats.ChunksFlushed++
		}

		if flushErr := bw.Flush(); flushErr != nil && writeErr == nil {
			writeErr = flushErr
		}
		doneCh <- writerOutcome{stats: stats, err: writeErr}
	}()

	return &EdnWriter{
		ch:             ch,
		doneCh:         doneCh,
		flushThreshold: flushThreshold,
	}
}

func (w *EdnWriter) WorkerBuffer() *WorkerEdnBuffer {
	return &WorkerEdnBuffer{
		ch:             w.ch,
		buf:            make([]byte, 0, w.flushThreshold),
		flushThreshold: w.flushThreshold,
	}
}

func (w *EdnWriter) Finish() (WriterStats, error) {
	w.closeOnce.Do(func() {
		close(w.ch)
		w.finalOutcome = <-w.doneCh
	})
	return w.finalOutcome.stats, w.finalOutcome.err
}

// WorkerEdnBuffer buffers complete ND-EDN lines per worker goroutine and flushes at 64 KiB without slice aliasing.
type WorkerEdnBuffer struct {
	ch             chan<- writeChunk
	buf            []byte
	lines          uint64
	flushThreshold int
}

func (b *WorkerEdnBuffer) PushLine(line string) error {
	trimmed := strings.TrimRight(line, "\r\n")
	if trimmed == "" {
		return nil
	}
	if strings.ContainsRune(trimmed, '\n') {
		return errors.New("ND-EDN line must not contain embedded newlines")
	}

	b.buf = append(b.buf, trimmed...)
	b.buf = append(b.buf, '\n')
	b.lines++

	if len(b.buf) >= b.flushThreshold {
		return b.Flush()
	}
	return nil
}

func (b *WorkerEdnBuffer) PushFileDone(marker FileDoneMarker) error {
	payload, err := json.Marshal(marker)
	if err != nil {
		return err
	}
	b.buf = append(b.buf, fileDonePrefix...)
	b.buf = append(b.buf, payload...)
	b.buf = append(b.buf, '\n')
	b.lines++

	if len(b.buf) >= b.flushThreshold {
		return b.Flush()
	}
	return nil
}

func (b *WorkerEdnBuffer) Flush() error {
	if len(b.buf) == 0 {
		return nil
	}
	// Replace backing slice so the writer goroutine owns `data` exclusively (zero data race).
	data := b.buf
	lines := b.lines
	b.buf = make([]byte, 0, b.flushThreshold)
	b.lines = 0

	b.ch <- writeChunk{data: data, lines: lines}
	return nil
}

// hashId computes a deterministic non-zero 62-bit FNV-1a entity ID matching lena_protocol::id::stable_entity_id.
func hashId(s string) uint64 {
	h := fnv.New64a()
	_, _ = h.Write([]byte(s))
	masked := h.Sum64() & StableIDMask
	if masked == 0 {
		return 1
	}
	return masked
}

// callSiteId computes a deterministic 62-bit FNV-1a call-site ID matching lena_protocol::id::call_site_id bit-for-bit.
func callSiteId(file string, line, col int64, ordinal uint64, callerFqsn, targetFqsn string) uint64 {
	h := fnv.New64a()
	var numBuf [8]byte
	zero := [1]byte{0}

	_, _ = h.Write([]byte("call"))
	_, _ = h.Write(zero[:])
	_, _ = h.Write([]byte(file))
	_, _ = h.Write(zero[:])

	binary.LittleEndian.PutUint64(numBuf[:], uint64(line))
	_, _ = h.Write(numBuf[:])
	_, _ = h.Write(zero[:])

	binary.LittleEndian.PutUint64(numBuf[:], uint64(col))
	_, _ = h.Write(numBuf[:])
	_, _ = h.Write(zero[:])

	binary.LittleEndian.PutUint64(numBuf[:], ordinal)
	_, _ = h.Write(numBuf[:])
	_, _ = h.Write(zero[:])

	_, _ = h.Write([]byte(callerFqsn))
	_, _ = h.Write(zero[:])
	_, _ = h.Write([]byte(targetFqsn))

	masked := h.Sum64() & StableIDMask
	if masked == 0 {
		return 1
	}
	return masked
}

func resolveThreadBudget(cliThreads int, envVal string, hostCores int) int {
	if cliThreads > 0 {
		return cliThreads
	}
	if trimmed := strings.TrimSpace(envVal); trimmed != "" {
		if parsed, err := strconv.Atoi(trimmed); err == nil && parsed > 0 {
			return parsed
		}
	}
	if hostCores > 0 {
		return hostCores
	}
	return 1
}

func normalizeRelPath(targetRoot, filePath string) string {
	cleanRoot := strings.TrimSuffix(strings.TrimPrefix(filepath.ToSlash(targetRoot), "./"), "/")
	cleanFile := strings.TrimPrefix(filepath.ToSlash(filePath), "./")

	if rel, err := filepath.Rel(targetRoot, filePath); err == nil {
		relSlash := filepath.ToSlash(rel)
		if !strings.HasPrefix(relSlash, "..") && relSlash != "." {
			return strings.TrimPrefix(relSlash, "./")
		}
	}

	if cleanRoot != "" && cleanRoot != "." && strings.HasPrefix(cleanFile, cleanRoot+"/") {
		return strings.TrimPrefix(cleanFile, cleanRoot+"/")
	}
	return cleanFile
}

func escapeString(s string) string {
	s = strings.ReplaceAll(s, "\\", "\\\\")
	s = strings.ReplaceAll(s, "\"", "\\\"")
	s = strings.ReplaceAll(s, "\n", "\\n")
	s = strings.ReplaceAll(s, "\r", "\\r")
	s = strings.ReplaceAll(s, "\t", "\\t")
	return s
}

func getExprName(expr ast.Expr) string {
	switch e := expr.(type) {
	case *ast.Ident:
		return e.Name
	case *ast.SelectorExpr:
		return getExprName(e.X) + "." + e.Sel.Name
	default:
		return "unknown"
	}
}

func unwrapReceiverTypeName(expr ast.Expr) string {
	switch t := expr.(type) {
	case *ast.StarExpr:
		return unwrapReceiverTypeName(t.X)
	case *ast.Ident:
		return t.Name
	case *ast.IndexExpr:
		return unwrapReceiverTypeName(t.X)
	case *ast.IndexListExpr:
		return unwrapReceiverTypeName(t.X)
	default:
		return ""
	}
}

// getContainer returns the receiver struct name if the function is a method.
func getContainer(decl *ast.FuncDecl) string {
	if decl.Recv != nil && len(decl.Recv.List) > 0 {
		return unwrapReceiverTypeName(decl.Recv.List[0].Type)
	}
	return ""
}

type SymbolTable struct {
	symbols       map[string]uint64
	localPackages map[string]bool
	fileImports   map[string]map[string]string
}

func NewSymbolTable() *SymbolTable {
	return &SymbolTable{
		symbols:       make(map[string]uint64),
		localPackages: make(map[string]bool),
		fileImports:   make(map[string]map[string]string),
	}
}

type ParsedFile struct {
	Path    string
	PkgName string
	Tree    *ast.File
	Fset    *token.FileSet
}

type ExtractedGoCall struct {
	CalleeName string
	Line       int
	Col        int
}

type ExtractedGoFn struct {
	Name      string
	Fqsn      string
	Container string
	Signature string
	Doc       string
	StartLine int
	StartCol  int
	EndLine   int
	EndCol    int
	Calls     []ExtractedGoCall
}

// ExtractedGoFile holds owned AST extraction data so *ast.File and *token.FileSet can be GC'd after Pass 1.
type ExtractedGoFile struct {
	DiskPath  string
	RelPath   string
	Bytes     uint64
	PkgName   string
	Imports   map[string]string
	Functions []ExtractedGoFn
}

func extractGoFileFromAST(fset *token.FileSet, tree *ast.File, diskPath, relPath string, sizeBytes uint64) *ExtractedGoFile {
	pkgName := tree.Name.Name
	localImports := make(map[string]string, len(tree.Imports))
	for _, imp := range tree.Imports {
		impPath := strings.Trim(imp.Path.Value, "\"`")
		alias := filepath.Base(impPath)
		if imp.Name != nil {
			alias = imp.Name.Name
		}
		localImports[alias] = impPath
	}

	var sigBuf bytes.Buffer
	var functions []ExtractedGoFn

	ast.Inspect(tree, func(n ast.Node) bool {
		decl, ok := n.(*ast.FuncDecl)
		if !ok {
			return true
		}

		fnName := decl.Name.Name
		container := getContainer(decl)
		var fnFqsn string
		if container != "" {
			fnFqsn = fmt.Sprintf("go:%s/%s.%s", pkgName, container, fnName)
		} else {
			fnFqsn = fmt.Sprintf("go:%s/%s", pkgName, fnName)
		}

		startPos := fset.Position(decl.Pos())
		endPos := fset.Position(decl.End())

		sigBuf.Reset()
		_ = printer.Fprint(&sigBuf, fset, decl.Type)
		sigStr := "func " + fnName + strings.TrimPrefix(sigBuf.String(), "func")

		docText := ""
		if decl.Doc != nil {
			docText = strings.TrimSpace(decl.Doc.Text())
		}

		var calls []ExtractedGoCall
		if decl.Body != nil {
			ast.Inspect(decl.Body, func(bn ast.Node) bool {
				if call, isCall := bn.(*ast.CallExpr); isCall {
					calleeName := getExprName(call.Fun)
					if calleeName != "unknown" {
						callPos := fset.Position(call.Pos())
						calls = append(calls, ExtractedGoCall{
							CalleeName: calleeName,
							Line:       callPos.Line,
							Col:        callPos.Column,
						})
					}
				}
				return true
			})
		}

		functions = append(functions, ExtractedGoFn{
			Name:      fnName,
			Fqsn:      fnFqsn,
			Container: container,
			Signature: sigStr,
			Doc:       docText,
			StartLine: startPos.Line,
			StartCol:  startPos.Column,
			EndLine:   endPos.Line,
			EndCol:    endPos.Column,
			Calls:     calls,
		})
		return true
	})

	return &ExtractedGoFile{
		DiskPath:  diskPath,
		RelPath:   relPath,
		Bytes:     sizeBytes,
		PkgName:   pkgName,
		Imports:   localImports,
		Functions: functions,
	}
}

func resolveGoCallTarget(
	calleeName string,
	pkgName string,
	localImports map[string]string,
	table *SymbolTable,
) (calleeFqsn, calleeMod, atomicName string, isExternal bool) {
	parts := strings.SplitN(calleeName, ".", 2)
	if len(parts) == 2 {
		pkgAlias := parts[0]
		calleeTarget := parts[1]
		atomicName = calleeTarget
		if lastDot := strings.LastIndex(atomicName, "."); lastDot != -1 {
			atomicName = atomicName[lastDot+1:]
		}

		if fullPkg, ok := localImports[pkgAlias]; ok {
			calleeFqsn = fmt.Sprintf("go:%s/%s", fullPkg, calleeTarget)
			calleeMod = fullPkg
			_, symKnown := table.symbols[calleeFqsn]
			basePkg := filepath.Base(fullPkg)
			isExternal = !symKnown && !table.localPackages[fullPkg] && !table.localPackages[basePkg]
			return calleeFqsn, calleeMod, atomicName, isExternal
		}

		methodCandidate := fmt.Sprintf("go:%s/%s.%s", pkgName, pkgAlias, calleeTarget)
		if _, isLocalMethod := table.symbols[methodCandidate]; isLocalMethod {
			return methodCandidate, pkgName, atomicName, false
		}

		calleeFqsn = fmt.Sprintf("go:%s/%s", pkgAlias, calleeTarget)
		calleeMod = pkgAlias
		_, symKnown := table.symbols[calleeFqsn]
		isExternal = !symKnown && !table.localPackages[pkgAlias]
		return calleeFqsn, calleeMod, atomicName, isExternal
	}

	calleeFqsn = fmt.Sprintf("go:%s/%s", pkgName, calleeName)
	return calleeFqsn, pkgName, calleeName, false
}

func emitExtractedGoFileInto(
	file *ExtractedGoFile,
	table *SymbolTable,
	out *WorkerEdnBuffer,
	workerEmittedExternals map[uint64]bool,
	lineBuf *bytes.Buffer,
	emitFileDone bool,
) (uint64, error) {
	var intrinsicFacts uint64
	var stubFacts uint64

	pkgName := file.PkgName
	filename := file.RelPath
	escapedFilename := escapeString(filename)
	escapedPkg := escapeString(pkgName)

	// 1. Emit Module Entity
	modFqsn := fmt.Sprintf("go:%s", pkgName)
	modId := hashId(modFqsn)

	lineBuf.Reset()
	fmt.Fprintf(
		lineBuf,
		"[[:db/add %d :entity/type :type/module] [:db/add %d :entity/language :lang/go] [:db/add %d :symbol/fqsn \"%s\"] [:db/add %d :symbol/module \"%s\"] [:db/add %d :symbol/name \"%s\"] [:db/add %d :location/file \"%s\"]]",
		modId, modId, modId, escapeString(modFqsn), modId, escapedPkg, modId, escapedPkg, modId, escapedFilename,
	)
	if err := out.PushLine(lineBuf.String()); err != nil {
		return 0, err
	}
	intrinsicFacts += 6

	// 2. Emit Function, External Stub (per-worker causal ordering), and Call-Site Entities
	for _, fn := range file.Functions {
		fnId := hashId(fn.Fqsn)
		kind := ":kind/fn"
		if fn.Container != "" {
			kind = ":kind/method"
		}

		var fnFactCount uint64 = 12
		lineBuf.Reset()
		fmt.Fprintf(
			lineBuf,
			"[[:db/add %d :entity/type :type/function] "+
				"[:db/add %d :entity/language :lang/go] "+
				"[:db/add %d :symbol/fqsn \"%s\"] "+
				"[:db/add %d :symbol/module \"%s\"] "+
				"[:db/add %d :symbol/name \"%s\"] "+
				"[:db/add %d :symbol/kind %s] "+
				"[:db/add %d :code/signature \"%s\"] "+
				"[:db/add %d :parent/entity %d] "+
				"[:db/add %d :location/file \"%s\"] "+
				"[:db/add %d :location/start-line %d] "+
				"[:db/add %d :location/start-col %d] "+
				"[:db/add %d :location/end-line %d]",
			fnId,
			fnId,
			fnId, escapeString(fn.Fqsn),
			fnId, escapedPkg,
			fnId, escapeString(fn.Name),
			fnId, kind,
			fnId, escapeString(fn.Signature),
			fnId, modId,
			fnId, escapedFilename,
			fnId, fn.StartLine,
			fnId, fn.StartCol,
			fnId, fn.EndLine,
		)
		if fn.EndCol > 0 {
			fmt.Fprintf(lineBuf, " [:db/add %d :location/end-col %d]", fnId, fn.EndCol)
			fnFactCount++
		}
		if fn.Container != "" {
			fmt.Fprintf(lineBuf, " [:db/add %d :symbol/container \"%s\"]", fnId, escapeString(fn.Container))
			fnFactCount++
		}
		if fn.Doc != "" {
			fmt.Fprintf(lineBuf, " [:db/add %d :doc/text \"%s\"]", fnId, escapeString(fn.Doc))
			fnFactCount++
		}
		lineBuf.WriteByte(']')
		if err := out.PushLine(lineBuf.String()); err != nil {
			return 0, err
		}
		intrinsicFacts += fnFactCount

		for idx, call := range fn.Calls {
			calleeFqsn, calleeMod, atomicName, isExternal := resolveGoCallTarget(
				call.CalleeName,
				pkgName,
				file.Imports,
				table,
			)
			calleeId := hashId(calleeFqsn)
			csId := callSiteId(
				filename,
				int64(call.Line),
				int64(call.Col),
				uint64(idx),
				fn.Fqsn,
				calleeFqsn,
			)

			// Emit external stub strictly before the call-site in this worker's stream
			// so causal ordering holds across concurrent goroutines and crash boundaries.
			if isExternal && !workerEmittedExternals[calleeId] && atomicName != "" {
				lineBuf.Reset()
				fmt.Fprintf(
					lineBuf,
					"[[:db/add %d :symbol/fqsn \"%s\"] [:db/add %d :symbol/name \"%s\"] [:db/add %d :symbol/module \"%s\"] [:db/add %d :symbol/external true]]",
					calleeId, escapeString(calleeFqsn),
					calleeId, escapeString(atomicName),
					calleeId, escapeString(calleeMod),
					calleeId,
				)
				if err := out.PushLine(lineBuf.String()); err != nil {
					return 0, err
				}
				workerEmittedExternals[calleeId] = true
				stubFacts += 4
			}

			lineBuf.Reset()
			fmt.Fprintf(
				lineBuf,
				"[[:db/add %d :entity/type :type/call-site] [:db/add %d :call/caller %d] [:db/add %d :call/callee %d] [:db/add %d :location/file \"%s\"] [:db/add %d :location/start-line %d] [:db/add %d :location/start-col %d]]",
				csId, csId, fnId, csId, calleeId, csId, escapedFilename, csId, call.Line, csId, call.Col,
			)
			if err := out.PushLine(lineBuf.String()); err != nil {
				return 0, err
			}
			intrinsicFacts += 6
		}
	}

	if emitFileDone {
		if err := out.PushFileDone(FileDoneMarker{
			File:    file.DiskPath,
			RelPath: file.RelPath,
			Bytes:   file.Bytes,
			Facts:   intrinsicFacts,
		}); err != nil {
			return 0, err
		}
	}

	return intrinsicFacts + stubFacts, nil
}

func discoverSymbols(file *ParsedFile, table *SymbolTable) {
	extracted := extractGoFileFromAST(file.Fset, file.Tree, file.Path, file.Path, 0)
	table.fileImports[file.Path] = extracted.Imports
	table.localPackages[extracted.PkgName] = true
	for _, fn := range extracted.Functions {
		table.symbols[fn.Fqsn] = hashId(fn.Fqsn)
	}
}

func emitFacts(file *ParsedFile, table *SymbolTable) []string {
	extracted := extractGoFileFromAST(file.Fset, file.Tree, file.Path, file.Path, 0)
	if existingImports, ok := table.fileImports[file.Path]; ok {
		extracted.Imports = existingImports
	}

	var outBuf bytes.Buffer
	writer := NewEdnWriterWithSink(&outBuf, 16*1024, 16*1024, 4)
	worker := writer.WorkerBuffer()
	var lineBuf bytes.Buffer
	emittedExternals := make(map[uint64]bool)

	_, _ = emitExtractedGoFileInto(extracted, table, worker, emittedExternals, &lineBuf, false)
	_ = worker.Flush()
	_, _ = writer.Finish()

	trimmed := strings.TrimSpace(outBuf.String())
	if trimmed == "" {
		return nil
	}
	return strings.Split(trimmed, "\n")
}

func extractParseDiagPos(err error) (int, int) {
	var errList scanner.ErrorList
	if errors.As(err, &errList) && len(errList) > 0 {
		pos := errList[0].Pos
		if pos.Line > 0 {
			col := pos.Column
			if col <= 0 {
				col = 1
			}
			return pos.Line, col
		}
	}
	return 1, 1
}

// RunTwoPass preserves backward compatibility for existing unit tests while emitting v2 sidecar telemetry.
func RunTwoPass(fset *token.FileSet, paths []string) ([]string, error) {
	emitter := NewSidecarEmitter(os.Stderr)
	table := NewSymbolTable()
	var parsedFiles []*ParsedFile

	initEv := newProgressEvent("init")
	initEv.Total = u64Ptr(uint64(len(paths)))
	emitter.EmitProgress(initEv)

	for i, path := range paths {
		pEv := newProgressEvent("parsing")
		pEv.Total = u64Ptr(uint64(len(paths)))
		pEv.Done = u64Ptr(uint64(i + 1))
		pEv.File = strPtr(path)
		emitter.EmitProgress(pEv)

		node, err := parser.ParseFile(fset, path, nil, parser.ParseComments|parser.AllErrors)
		if err != nil {
			line, col := extractParseDiagPos(err)
			emitter.EmitDiag("error", path, line, col, "", "ParseError", err.Error())
			if node == nil {
				continue
			}
		}
		pf := &ParsedFile{
			Path:    filepath.ToSlash(path),
			PkgName: node.Name.Name,
			Tree:    node,
			Fset:    fset,
		}
		discoverSymbols(pf, table)
		parsedFiles = append(parsedFiles, pf)
	}

	var allFacts []string
	for _, pf := range parsedFiles {
		allFacts = append(allFacts, emitFacts(pf, table)...)
	}
	return allFacts, nil
}

func runParallelPipeline(
	files []ManifestFile,
	seededSymbols []SeededSymbol,
	skippedUnchanged uint64,
	discoverMs uint64,
	threads int,
	emitter *SidecarEmitter,
	writer *EdnWriter,
) error {
	if threads < 1 {
		threads = 1
	}

	totalFiles := uint64(len(files))
	var totalBytes uint64
	for _, f := range files {
		totalBytes += f.Bytes
	}

	initEv := newProgressEvent("init")
	initEv.Total = u64Ptr(totalFiles)
	initEv.TotalBytes = u64Ptr(totalBytes)
	emitter.EmitProgress(initEv)

	if len(files) == 0 {
		if _, err := writer.Finish(); err != nil {
			return err
		}
		doneEv := newProgressEvent("done")
		doneEv.FilesDiscovered = u64Ptr(skippedUnchanged)
		doneEv.FilesParsed = u64Ptr(0)
		doneEv.FilesFailed = u64Ptr(0)
		doneEv.FilesSkipped = u64Ptr(skippedUnchanged)
		doneEv.FactsEmitted = u64Ptr(0)
		doneEv.DiscoverMs = u64Ptr(discoverMs)
		doneEv.ParseMs = u64Ptr(0)
		doneEv.EmitMs = u64Ptr(0)
		emitter.EmitProgress(doneEv)
		return nil
	}

	workerCount := threads
	if workerCount > len(files) {
		workerCount = len(files)
	}

	// Pass 1: Parallel AST parsing with an independent token.FileSet per file (zero mutex contention)
	parseStart := time.Now()
	parseTracker := NewAtomicPhaseTracker(emitter, "parsing", totalFiles, totalBytes)
	extractedSlots := make([]*ExtractedGoFile, len(files))
	var parseCursor atomic.Int64
	var parseWg sync.WaitGroup

	for w := 0; w < workerCount; w++ {
		parseWg.Add(1)
		go func() {
			defer parseWg.Done()
			for {
				idx := int(parseCursor.Add(1) - 1)
				if idx >= len(files) {
					return
				}
				mf := files[idx]
				localFset := token.NewFileSet()
				node, err := parser.ParseFile(localFset, mf.Path, nil, parser.ParseComments|parser.AllErrors)
				if err != nil {
					line, col := extractParseDiagPos(err)
					emitter.EmitDiag("error", mf.RelPath, line, col, "", "ParseError", err.Error())
					if node == nil {
						parseTracker.RecordFailure(mf.RelPath, mf.Bytes)
						continue
					}
				}

				extractedSlots[idx] = extractGoFileFromAST(localFset, node, mf.Path, mf.RelPath, mf.Bytes)
				parseTracker.RecordFile(mf.RelPath, mf.Bytes, 0)
			}
		}()
	}
	parseWg.Wait()
	parseMs := uint64(time.Since(parseStart).Milliseconds())

	extractedFiles := make([]*ExtractedGoFile, 0, len(files))
	var emitBytesTotal uint64
	for _, item := range extractedSlots {
		if item != nil {
			extractedFiles = append(extractedFiles, item)
			emitBytesTotal += item.Bytes
		}
	}

	// Merge SymbolTable from Pass 1 results + seeded symbols hydrated from MesoDB
	table := NewSymbolTable()
	for _, sym := range seededSymbols {
		if strings.HasPrefix(sym.Fqsn, "go:") {
			table.symbols[sym.Fqsn] = hashId(sym.Fqsn)
			if sym.Module != "" {
				table.localPackages[sym.Module] = true
			} else {
				rest := strings.TrimPrefix(sym.Fqsn, "go:")
				if slashIdx := strings.LastIndex(rest, "/"); slashIdx > 0 {
					table.localPackages[rest[:slashIdx]] = true
				}
			}
		}
	}
	for _, ef := range extractedFiles {
		table.localPackages[ef.PkgName] = true
		for _, fn := range ef.Functions {
			table.symbols[fn.Fqsn] = hashId(fn.Fqsn)
		}
	}

	// Pass 2: Parallel ND-EDN emission -> dedicated 256 KiB writer goroutine
	emitStart := time.Now()
	emitTracker := NewAtomicPhaseTracker(emitter, "emitting", uint64(len(extractedFiles)), emitBytesTotal)

	var emitErrMu sync.Mutex
	var firstEmitErr error
	recordEmitErr := func(err error) {
		emitErrMu.Lock()
		if firstEmitErr == nil {
			firstEmitErr = err
		}
		emitErrMu.Unlock()
	}

	if len(extractedFiles) > 0 {
		emitWorkers := threads
		if emitWorkers > len(extractedFiles) {
			emitWorkers = len(extractedFiles)
		}

		var emitCursor atomic.Int64
		var emitWg sync.WaitGroup

		for w := 0; w < emitWorkers; w++ {
			emitWg.Add(1)
			go func() {
				defer emitWg.Done()
				workerBuf := writer.WorkerBuffer()
				emittedExternals := make(map[uint64]bool)
				var lineBuf bytes.Buffer
				lineBuf.Grow(1024)

				for {
					idx := int(emitCursor.Add(1) - 1)
					if idx >= len(extractedFiles) {
						break
					}
					ef := extractedFiles[idx]
					factsCount, err := emitExtractedGoFileInto(
						ef,
						table,
						workerBuf,
						emittedExternals,
						&lineBuf,
						true,
					)
					if err != nil {
						emitter.EmitDiag("error", ef.RelPath, 1, 1, "", "EmissionError", err.Error())
						emitTracker.RecordFailure(ef.RelPath, ef.Bytes)
						recordEmitErr(err)
						continue
					}
					emitTracker.RecordFile(ef.RelPath, ef.Bytes, factsCount)
				}

				if err := workerBuf.Flush(); err != nil {
					recordEmitErr(err)
				}
			}()
		}
		emitWg.Wait()
	}

	emitMs := uint64(time.Since(emitStart).Milliseconds())
	writerStats, finishErr := writer.Finish()
	if firstEmitErr != nil {
		return firstEmitErr
	}
	if finishErr != nil {
		return finishErr
	}

	factsEmitted := emitTracker.facts.Load()
	if writerStats.LinesWritten > factsEmitted {
		factsEmitted = writerStats.LinesWritten
	}

	doneEv := newProgressEvent("done")
	doneEv.FilesDiscovered = u64Ptr(totalFiles + skippedUnchanged)
	doneEv.FilesParsed = u64Ptr(uint64(len(extractedFiles)))
	doneEv.FilesFailed = u64Ptr(parseTracker.failed.Load() + emitTracker.failed.Load())
	doneEv.FilesSkipped = u64Ptr(skippedUnchanged)
	doneEv.FactsEmitted = u64Ptr(factsEmitted)
	doneEv.DiscoverMs = u64Ptr(discoverMs)
	doneEv.ParseMs = u64Ptr(parseMs)
	doneEv.EmitMs = u64Ptr(emitMs)
	emitter.EmitProgress(doneEv)

	return nil
}

func collectGoFiles(targetDir string) ([]ManifestFile, error) {
	info, err := os.Stat(targetDir)
	if err != nil {
		return nil, err
	}
	if !info.IsDir() {
		if strings.HasSuffix(targetDir, ".go") {
			parent := filepath.Dir(targetDir)
			return []ManifestFile{{
				Path:    targetDir,
				RelPath: normalizeRelPath(parent, targetDir),
				Bytes:   uint64(info.Size()),
			}}, nil
		}
		return nil, nil
	}

	var files []ManifestFile
	walkErr := filepath.WalkDir(targetDir, func(path string, d os.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		if d.IsDir() {
			name := d.Name()
			if name == ".git" || name == ".lena" || name == "vendor" || name == "node_modules" || name == "target" {
				return filepath.SkipDir
			}
			return nil
		}
		if strings.HasSuffix(d.Name(), ".go") {
			var size uint64
			if fi, statErr := d.Info(); statErr == nil && fi.Size() > 0 {
				size = uint64(fi.Size())
			}
			files = append(files, ManifestFile{
				Path:    path,
				RelPath: normalizeRelPath(targetDir, path),
				Bytes:   size,
			})
		}
		return nil
	})
	if walkErr != nil {
		return nil, walkErr
	}

	sort.Slice(files, func(i, j int) bool {
		return files[i].RelPath < files[j].RelPath
	})
	return files, nil
}

func main() {
	showVersion := flag.Bool("version", false, "Print adapter version")
	showV := flag.Bool("v", false, "Print adapter version")
	threadsFlag := flag.Int("threads", 0, "Worker goroutine budget")
	manifestFlag := flag.String("manifest", "", "Path to pre-processing AdapterManifest JSON file")
	flag.Parse()

	if *showVersion || *showV {
		fmt.Printf("lena-adapter-go %s\n", AdapterVersion)
		os.Exit(0)
	}

	args := flag.Args()
	targetDir := "."
	if len(args) >= 1 {
		targetDir = args[0]
	} else if *manifestFlag == "" {
		fmt.Fprintln(os.Stderr, "Usage: lena-adapter-go [--threads N] [--manifest path] <target_directory>")
		os.Exit(1)
	}

	threads := resolveThreadBudget(*threadsFlag, os.Getenv("LENA_THREADS"), runtime.NumCPU())
	emitter := NewSidecarEmitter(os.Stderr)

	discoverStart := time.Now()
	var (
		files            []ManifestFile
		seededSymbols    []SeededSymbol
		skippedUnchanged uint64
	)

	if *manifestFlag != "" {
		manifest, err := readAdapterManifest(*manifestFlag)
		if err != nil {
			fmt.Fprintf(os.Stderr, "Failed to read manifest %s: %v\n", *manifestFlag, err)
			os.Exit(1)
		}
		files = manifest.Files
		seededSymbols = manifest.SeededSymbols
		if manifest.SkippedUnchangedFiles > 0 {
			skippedUnchanged = uint64(manifest.SkippedUnchangedFiles)
		}
	} else {
		emitter.EmitProgress(newProgressEvent("discovering"))
		discovered, err := collectGoFiles(targetDir)
		if err != nil {
			fmt.Fprintf(os.Stderr, "Failed to scan directory %s: %v\n", targetDir, err)
			os.Exit(1)
		}
		files = discovered
	}
	discoverMs := uint64(time.Since(discoverStart).Milliseconds())

	writer := NewEdnWriterStdout()
	if err := runParallelPipeline(
		files,
		seededSymbols,
		skippedUnchanged,
		discoverMs,
		threads,
		emitter,
		writer,
	); err != nil {
		fmt.Fprintf(os.Stderr, "Error processing Go files: %v\n", err)
		os.Exit(1)
	}
}
