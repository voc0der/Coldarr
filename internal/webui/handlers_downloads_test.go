package webui

import (
	"html"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
	"time"

	"github.com/vocoder/coldarr/internal/config"
	"github.com/vocoder/coldarr/internal/mover"
	"github.com/vocoder/coldarr/internal/scheduler"
	"github.com/vocoder/coldarr/internal/secrets"
	"github.com/vocoder/coldarr/internal/torrents"
)

// TestDownloads_PlanThenMove walks the downloads lifecycle through the GUI:
// the dry run lists what's ready, Move moves it - really, on disk - one at
// a time, and only once each has landed does it get the seed label.
func TestDownloads_PlanThenMove(t *testing.T) {
	srv := newDownloadsTestServer(t)
	srv.qb.add(t, finishedDownload("aaa", "Linux.ISO", "manual", srv.ssd))
	srv.qb.add(t, finishedDownload("bbb", "Movie.2020", "movies", srv.ssd))
	srv.qb.add(t, finishedDownload("ccc", "Movie.2020", "manual", srv.ssd)) // a cross-seed of bbb: same files
	srv.radarr.setImported("bbb")
	srv.qb.add(t, finishedDownload("ddd", "Not.Imported", "movies", srv.ssd))

	page := httptest.NewRecorder()
	srv.handleDownloadsPage(page, httptest.NewRequest(http.MethodGet, "/downloads", nil))
	body := page.Body.String()
	for _, want := range []string{"Linux.ISO", "Movie.2020", "+1 cross-seed", "Move these downloads", "Held back", "Radarr hasn&#39;t imported it yet"} {
		if !strings.Contains(body, want) {
			t.Errorf("dry run is missing %q", want)
		}
	}
	var planned []string
	for _, m := range srv.buildDownloadsPageData().Plan.Moves {
		planned = append(planned, m.Name)
	}
	if strings.Join(planned, ",") != "Linux.ISO,Movie.2020" {
		t.Errorf("planned = %v, want Not.Imported left out - its importer hasn't imported it", planned)
	}

	rec := serveForm(srv.handleDownloadsApplyStart, "/downloads/apply", nil)
	if rec.Code != http.StatusSeeOther {
		t.Fatalf("apply = %d:\n%s", rec.Code, rec.Body.String())
	}
	waitDownloadsIdle(t, srv.Server)

	for _, h := range []string{"aaa", "bbb", "ccc"} {
		got := srv.qb.torrent(h)
		if got.SavePath != srv.seed || got.Category != "seed" {
			t.Errorf("%s = %+v, want it on seed storage with the seed label", h, got)
		}
	}
	if got := srv.qb.torrent("ddd"); got.SavePath != srv.ssd || got.Category != "movies" {
		t.Errorf("ddd = %+v, want it left alone", got)
	}
	if _, err := os.Stat(filepath.Join(srv.seed, "Linux.ISO", "data.bin")); err != nil {
		t.Errorf("Linux.ISO isn't on seed storage: %v", err)
	}
	if _, err := os.Stat(filepath.Join(srv.ssd, "Movie.2020")); !os.IsNotExist(err) {
		t.Error("Movie.2020 should have left the download drive")
	}

	// The seed label is set only after each setLocation, never before.
	var order []string
	for _, p := range srv.qb.postedPaths() {
		order = append(order, strings.SplitN(p, "?", 2)[0])
	}
	if got := strings.Join(order, ","); got != "setLocation,createCategory,setCategory,setLocation,setCategory" {
		t.Errorf("writes = %s, want each move followed by its relabel, the pair in one request", got)
	}

	page = httptest.NewRecorder()
	srv.handleDownloadsPage(page, httptest.NewRequest(http.MethodGet, "/downloads", nil))
	body = page.Body.String()
	for _, want := range []string{"Last run", "2 moved, 0 failed", "Recent activity", "Linux.ISO"} {
		if !strings.Contains(body, want) {
			t.Errorf("after the run, the page is missing %q", want)
		}
	}

	// A status poll after the run tells htmx to reload the whole page.
	poll := httptest.NewRecorder()
	srv.handleDownloadsApplyStatusPartial(poll, httptest.NewRequest(http.MethodGet, "/downloads/apply/status/partial", nil))
	if poll.Header().Get("HX-Refresh") != "true" {
		t.Error("a finished run's status poll should refresh the page")
	}
}

// TestDownloads_RelabelOnly: a download already on seed storage that still
// has a download label - say Coldarr stopped between its move and its
// relabel - just gets the seed label.
func TestDownloads_RelabelOnly(t *testing.T) {
	srv := newDownloadsTestServer(t)
	srv.qb.add(t, finishedDownload("aaa", "Parked.ISO", "manual", srv.seed))

	page := httptest.NewRecorder()
	srv.handleDownloadsPage(page, httptest.NewRequest(http.MethodGet, "/downloads", nil))
	if !strings.Contains(page.Body.String(), "Relabel only") {
		t.Fatalf("the relabel should be offered:\n%s", page.Body.String())
	}
	serveForm(srv.handleDownloadsApplyStart, "/downloads/apply", nil)
	waitDownloadsIdle(t, srv.Server)
	if got := srv.qb.torrent("aaa"); got.Category != "seed" || got.SavePath != srv.seed {
		t.Errorf("aaa = %+v, want it relabeled in place", got)
	}
	if note := srv.currentDownloadsApplyStatus().Note; note != "Relabeled 1 of 1 download(s) already on seed storage." {
		t.Errorf("note = %q", note)
	}
}

// TestDownloads_RefusesWhileAnythingMoves: like the Plan page, the
// Downloads page shows no plan while qBittorrent is still moving
// something - and an apply can't start while another holds the lock.
func TestDownloads_RefusesWhileAnythingMoves(t *testing.T) {
	srv := newDownloadsTestServer(t)
	srv.qb.add(t, finishedDownload("aaa", "Linux.ISO", "manual", srv.ssd))
	srv.qb.add(t, fakeTorrent{Hash: "zzz", Name: "Elsewhere", Category: "other", SavePath: filepath.Join(srv.dir, "elsewhere"), State: "moving", Progress: 1})

	page := httptest.NewRecorder()
	srv.handleDownloadsPage(page, httptest.NewRequest(http.MethodGet, "/downloads", nil))
	if !strings.Contains(page.Body.String(), "qBittorrent is still moving or checking 1 download(s) (Elsewhere)") || strings.Contains(page.Body.String(), "Move these downloads") {
		t.Fatalf("expected the plan refused while qBittorrent moves:\n%s", page.Body.String())
	}
	rec := serveForm(srv.handleDownloadsApplyStart, "/downloads/apply", nil)
	if !strings.Contains(rec.Body.String(), "refusing to apply") {
		t.Errorf("apply while qBittorrent moves:\n%s", rec.Body.String())
	}

	// The library Plan page refuses too: moves in one domain can be
	// filling the disk the other measures.
	plan := srv.buildPlanData()
	if !strings.Contains(plan.Error, "qBittorrent is still moving") {
		t.Errorf("library plan error = %q, want qBittorrent's move named", plan.Error)
	}
}

func TestDownloads_ScheduledRun(t *testing.T) {
	srv := newDownloadsTestServer(t)
	apprise := newFakeApprise(t)
	if err := srv.connStore.Set("apprise", secrets.Connection{URL: apprise.URL}); err != nil {
		t.Fatal(err)
	}
	srv.cfg.Notifications.Verbose = true
	srv.cfg.Scheduler.RunTorrentPlan = scheduler.Schedule{Enabled: true, Unit: scheduler.Hourly, Every: 1}

	// Nothing to move: a run that says so.
	now := time.Now()
	srv.tick(now)
	if got := apprise.notifications(); len(got) != 1 || !strings.Contains(got[0]["title"], "nothing to move") {
		t.Fatalf("notifications = %+v", got)
	}
	if srv.taskState(taskRunTorrentPlan).LastRan.IsZero() {
		t.Error("a run with nothing to move still counts as run")
	}

	srv.qb.add(t, finishedDownload("aaa", "Linux.ISO", "manual", srv.ssd))
	srv.runScheduledDownloadsPlan(now.Add(2 * time.Hour))
	waitDownloadsIdle(t, srv.Server)
	got := waitForNotifications(t, apprise, 3)
	if !strings.Contains(got[1]["title"], "Scheduled downloads move finished") || !strings.Contains(got[1]["body"], "moved 1, failed 0") || !strings.Contains(got[2]["title"], "Moved Linux.ISO") {
		t.Errorf("notifications = %+v", got)
	}

	// Another apply holding the lock means skip this tick, not fail it.
	srv.qb.add(t, finishedDownload("bbb", "Other.ISO", "manual", srv.ssd))
	before := srv.taskState(taskRunTorrentPlan).LastRan
	srv.currentDownloadsRun.active.Store(true)
	srv.runScheduledDownloadsPlan(now.Add(4 * time.Hour))
	srv.currentDownloadsRun.active.Store(false)
	if after := srv.taskState(taskRunTorrentPlan).LastRan; !after.Equal(before) {
		t.Error("a skipped tick must not count as a run")
	}
	if got := srv.qb.torrent("bbb"); got.SavePath != srv.ssd {
		t.Error("nothing moves while another apply is in flight")
	}
}

// TestDownloads_ScheduledRunWithoutQbittorrent: the task fails loudly, once
// per slot, when download tiering isn't set up.
func TestDownloads_ScheduledRunWithoutQbittorrent(t *testing.T) {
	srv := newDownloadsTestServer(t)
	apprise := newFakeApprise(t)
	if err := srv.connStore.Set("apprise", secrets.Connection{URL: apprise.URL}); err != nil {
		t.Fatal(err)
	}
	if err := srv.connStore.Delete("qbittorrent"); err != nil {
		t.Fatal(err)
	}
	srv.runScheduledDownloadsPlan(time.Now())
	if got := apprise.notifications(); len(got) != 1 || got[0]["type"] != "failure" || !strings.Contains(got[0]["body"], "needs qBittorrent connected") {
		t.Fatalf("notifications = %+v", got)
	}
	page := httptest.NewRecorder()
	srv.handleDownloadsPage(page, httptest.NewRequest(http.MethodGet, "/downloads", nil))
	if !strings.Contains(page.Body.String(), "Download tiering needs qBittorrent connected") {
		t.Errorf("the page should explain what's missing:\n%s", page.Body.String())
	}
}

// doneSeedingServer has two downloads past a 1-day requirement, their
// trackers scanned, and one that isn't.
func doneSeedingServer(t *testing.T, mode config.RemovalMode) *downloadsTestServer {
	t.Helper()
	srv := newDownloadsTestServer(t)
	zero := 0
	srv.cfg.Torrents.Seeding = config.SeedingConfig{MinSeedDays: 1, GraceDays: &zero, Overrides: []config.TrackerOverride{{Host: "strict.example.org", MinSeedDays: 30}}}
	srv.cfg.Torrents.Removal = config.RemovalConfig{Mode: mode}
	srv.qb.add(t, finishedDownload("aaa", "Old.ISO", "seed", srv.seed))
	srv.qb.add(t, finishedDownload("bbb", "Other.ISO", "seed", srv.seed))
	srv.qb.add(t, finishedDownload("ccc", "Strict.ISO", "seed", srv.seed))
	srv.qb.trackers["aaa"] = []string{"tracker.example.org"}
	srv.qb.trackers["bbb"] = []string{"tracker.example.org"}
	srv.qb.trackers["ccc"] = []string{"strict.example.org"}
	if _, err := srv.scanTrackersNow(); err != nil {
		t.Fatal(err)
	}
	return srv
}

// removeNow clicks Remove these now on the Downloads page as it is now -
// sending back the list the page shows, as a browser would - and follows
// the redirect, returning the page it lands on.
func removeNow(t *testing.T, srv *downloadsTestServer) string {
	t.Helper()
	page := httptest.NewRecorder()
	srv.handleDownloadsPage(page, httptest.NewRequest(http.MethodGet, "/downloads", nil))
	return postRemoval(t, srv, shownRemovals(page.Body.String()))
}

// shownRemovals is the form a Downloads page's Remove now sends - nil when
// the page has no Remove now.
func shownRemovals(page string) url.Values {
	m := regexp.MustCompile(`name="removals" value="([^"]*)"`).FindStringSubmatch(page)
	if m == nil {
		return nil
	}
	return url.Values{"removals": {html.UnescapeString(m[1])}}
}

// postRemoval sends Remove now with form and follows its redirect,
// returning the page it lands on.
func postRemoval(t *testing.T, srv *downloadsTestServer, form url.Values) string {
	t.Helper()
	rec := serveForm(srv.handleDownloadsRemove, "/downloads/remove", form)
	if rec.Code != http.StatusSeeOther || rec.Header().Get("Location") != "/downloads" {
		t.Fatalf("remove now = %d to %q, want a redirect to /downloads - a rendered result would send the removal again on reload", rec.Code, rec.Header().Get("Location"))
	}
	page := httptest.NewRecorder()
	srv.handleDownloadsPage(page, httptest.NewRequest(http.MethodGet, "/downloads", nil))
	return page.Body.String()
}

func TestDownloads_RemovalModes(t *testing.T) {
	// Off: just a count.
	srv := doneSeedingServer(t, config.RemovalOff)
	page := httptest.NewRecorder()
	srv.handleDownloadsPage(page, httptest.NewRequest(http.MethodGet, "/downloads", nil))
	if !strings.Contains(page.Body.String(), "2 download(s) have met their seeding requirement. Removal is off") {
		t.Fatalf("off:\n%s", page.Body.String())
	}

	// Report: the list, and no button.
	srv = doneSeedingServer(t, config.RemovalReport)
	page = httptest.NewRecorder()
	srv.handleDownloadsPage(page, httptest.NewRequest(http.MethodGet, "/downloads", nil))
	body := page.Body.String()
	if !strings.Contains(body, "Report only: these would be removed") || !strings.Contains(body, "Old.ISO") || strings.Contains(body, "Remove these now") {
		t.Fatalf("report:\n%s", body)
	}
	if strings.Contains(body, "<td>Strict.ISO") {
		t.Error("a download short of its tracker's override is not done")
	}
	if body := removeNow(t, srv); !strings.Contains(body, "removal isn&#39;t set to remove") {
		t.Errorf("a crafted remove in report mode must be refused:\n%s", body)
	}
	if got := srv.qb.torrent("aaa"); got.Hash == "" {
		t.Fatal("report mode removed something")
	}
}

func TestDownloads_RemoveNow(t *testing.T) {
	srv := doneSeedingServer(t, config.RemovalRemove)
	srv.cfg.Torrents.Removal.MaxPerRun = 1
	apprise := newFakeApprise(t)
	if err := srv.connStore.Set("apprise", secrets.Connection{URL: apprise.URL}); err != nil {
		t.Fatal(err)
	}

	page := httptest.NewRecorder()
	srv.handleDownloadsPage(page, httptest.NewRequest(http.MethodGet, "/downloads", nil))
	if !strings.Contains(page.Body.String(), "Remove these now") || !strings.Contains(page.Body.String(), "1 more wait for later runs") {
		t.Fatalf("remove mode, capped at 1:\n%s", page.Body.String())
	}

	body := removeNow(t, srv)
	if !strings.Contains(body, "Removed 1 download(s)") || !strings.Contains(body, "One run removes at most 1, so 1 more done seeding wait for the next run.") {
		t.Fatalf("remove now:\n%s", body)
	}
	remaining := func() (gone, left []string) {
		for _, h := range []string{"aaa", "bbb", "ccc"} {
			if srv.qb.torrent(h).Hash == "" {
				gone = append(gone, h)
			} else {
				left = append(left, h)
			}
		}
		return gone, left
	}
	gone, left := remaining()
	if len(gone) != 1 || strings.Join(left, ",") == "aaa,bbb,ccc" {
		t.Fatalf("gone = %v, want exactly one removed under the cap", gone)
	}

	// The page it lands on offers the one the cap held back. Reloading it
	// is just a page view: nothing more goes, and the result isn't repeated.
	if !strings.Contains(body, "Remove these now") {
		t.Error("the download the cap held back should be offered for the next run")
	}
	reload := httptest.NewRecorder()
	srv.handleDownloadsPage(reload, httptest.NewRequest(http.MethodGet, "/downloads", nil))
	if strings.Contains(reload.Body.String(), "Removed 1 download(s)") {
		t.Error("a reload showed the removal's result again")
	}
	if again, _ := remaining(); len(again) != 1 {
		t.Errorf("gone after a reload = %v, want still just %v", again, gone)
	}
	names := map[string]string{"aaa": "Old.ISO", "bbb": "Other.ISO"}
	if _, err := os.Stat(filepath.Join(srv.seed, names[gone[0]])); !os.IsNotExist(err) {
		t.Error("its files should be deleted")
	}
	got := apprise.notifications()
	if len(got) != 1 || !strings.Contains(got[0]["body"], "removed 1 download(s)") || !strings.Contains(got[0]["body"], "1 more wait for the next run") {
		t.Errorf("notifications = %+v, want a summary even though verbose is off", got)
	}
	if !strings.Contains(body, "removed") || !strings.Contains(body, "Recent activity") {
		t.Errorf("the removal should be in the activity log:\n%s", body)
	}

	// Never alongside an apply.
	srv.currentDownloadsRun = &downloadsRun{done: make(chan struct{}), progress: mover.Run[torrents.MoveEntry](&torrents.Executor{}, nil, nil, mover.Options{})}
	srv.currentDownloadsRun.active.Store(true)
	body = removeNow(t, srv)
	srv.currentDownloadsRun.active.Store(false)
	if !strings.Contains(body, "an apply is running") {
		t.Errorf("remove during an apply:\n%s", body)
	}
}

// TestDownloads_RemoveNowStaleList: Remove now removes the list its page
// showed or nothing at all. A page left open while things changed, or one
// from before the list was sent, is refused - and the page that lands on
// shows the list as it is now, which removes.
func TestDownloads_RemoveNowStaleList(t *testing.T) {
	for _, tt := range []struct {
		name string
		// setup runs before the page loads, change after it.
		setup, change func(t *testing.T, srv *downloadsTestServer)
		// stale makes the form the click sends out of what the page showed.
		stale func(shown url.Values) url.Values
	}{
		{
			name: "another finished seeding since",
			change: func(t *testing.T, srv *downloadsTestServer) {
				srv.qb.add(t, finishedDownload("ddd", "New.ISO", "seed", srv.seed))
				srv.qb.trackers["ddd"] = []string{"tracker.example.org"}
				if _, err := srv.scanTrackersNow(); err != nil {
					t.Fatal(err)
				}
			},
		},
		{
			name:   "one was removed in qBittorrent since",
			change: func(t *testing.T, srv *downloadsTestServer) { srv.qb.drop("bbb") },
		},
		{
			name: "files the page said stay would now be deleted",
			setup: func(t *testing.T, srv *downloadsTestServer) {
				// A cross-seed of Old.ISO that isn't done keeps its files.
				cross := finishedDownload("xxx", "Old.ISO.cross", "seed", srv.seed)
				cross.ContentPath = filepath.Join(srv.seed, "Old.ISO")
				srv.qb.add(t, cross)
				srv.qb.trackers["xxx"] = []string{"strict.example.org"}
				if _, err := srv.scanTrackersNow(); err != nil {
					t.Fatal(err)
				}
			},
			change: func(t *testing.T, srv *downloadsTestServer) { srv.qb.drop("xxx") },
		},
		{
			name:  "a page from before the list was sent",
			stale: func(url.Values) url.Values { return nil },
		},
	} {
		t.Run(tt.name, func(t *testing.T) {
			srv := doneSeedingServer(t, config.RemovalRemove)
			if tt.setup != nil {
				tt.setup(t, srv)
			}
			page := httptest.NewRecorder()
			srv.handleDownloadsPage(page, httptest.NewRequest(http.MethodGet, "/downloads", nil))
			form := shownRemovals(page.Body.String())
			if form == nil {
				t.Fatalf("the page should offer Remove now:\n%s", page.Body.String())
			}
			if tt.change != nil {
				tt.change(t, srv)
			}
			if tt.stale != nil {
				form = tt.stale(form)
			}

			body := postRemoval(t, srv, form)
			if !strings.Contains(body, "refusing to remove anything: the list has changed since the page was loaded") {
				t.Fatalf("a stale list should be refused:\n%s", body)
			}
			if srv.qb.torrent("aaa").Hash == "" {
				t.Fatal("Old.ISO was removed from a stale list")
			}
			if _, err := os.Stat(filepath.Join(srv.seed, "Old.ISO", "data.bin")); err != nil {
				t.Fatalf("Old.ISO's files: %v", err)
			}

			if body := postRemoval(t, srv, shownRemovals(body)); !strings.Contains(body, "Removed ") || strings.Contains(body, "refusing") {
				t.Errorf("the list as it is now should remove:\n%s", body)
			}
			if srv.qb.torrent("aaa").Hash != "" {
				t.Error("Old.ISO should be gone once the list as it is now is confirmed")
			}
		})
	}
}

func TestScheduledExpireSeeds(t *testing.T) {
	for _, tt := range []struct {
		mode      config.RemovalMode
		wantTitle string
		wantBody  string
		removed   bool
	}{
		{mode: config.RemovalOff, wantTitle: "removal is off"},
		{mode: config.RemovalReport, wantTitle: "Finished seeds (report only)", wantBody: "2 download(s) would be removed"},
		{mode: config.RemovalRemove, wantTitle: "Scheduled removal of finished seeds", wantBody: "removed 2 download(s)", removed: true},
	} {
		t.Run(string(tt.mode), func(t *testing.T) {
			srv := doneSeedingServer(t, tt.mode)
			apprise := newFakeApprise(t)
			if err := srv.connStore.Set("apprise", secrets.Connection{URL: apprise.URL}); err != nil {
				t.Fatal(err)
			}
			now := time.Now()
			srv.runScheduledExpireSeeds(now)
			got := apprise.notifications()
			if len(got) != 1 || !strings.Contains(got[0]["title"], tt.wantTitle) || !strings.Contains(got[0]["body"], tt.wantBody) {
				t.Fatalf("notifications = %+v", got)
			}
			if gone := srv.qb.torrent("aaa").Hash == ""; gone != tt.removed {
				t.Errorf("aaa removed = %v, want %v", gone, tt.removed)
			}
			if !srv.taskState(taskExpireSeeds).LastRan.Equal(now) {
				t.Error("the run should count")
			}
		})
	}
}

// TestDownloads_RemovalGuards: each guard in front of removal refuses
// before anything is removed - from the page, and from the scheduled task,
// which skips the tick (no notification, the run not counted) for what
// clears up on its own, and fails, notified and counted, for what doesn't.
func TestDownloads_RemovalGuards(t *testing.T) {
	for _, tt := range []struct {
		name    string
		setup   func(t *testing.T, srv *downloadsTestServer)
		want    string
		skipped bool
	}{
		{
			name: "qBittorrent still moving something",
			setup: func(t *testing.T, srv *downloadsTestServer) {
				srv.qb.add(t, fakeTorrent{Hash: "zzz", Name: "Elsewhere", Category: "other", SavePath: filepath.Join(srv.dir, "elsewhere"), State: "moving", Progress: 1})
			},
			want:    "refusing to remove anything: qBittorrent is still moving",
			skipped: true,
		},
		{
			name: "qBittorrent unreachable",
			setup: func(t *testing.T, srv *downloadsTestServer) {
				if err := srv.connStore.Set("qbittorrent", secrets.Connection{URL: "http://127.0.0.1:1"}); err != nil {
					t.Fatal(err)
				}
			},
			want:    "checking qBittorrent for in-flight moves",
			skipped: true,
		},
		{
			name:    "another run holds the lock",
			setup:   func(t *testing.T, srv *downloadsTestServer) { srv.holdLock(t) },
			want:    "another apply is running",
			skipped: true,
		},
		{
			name: "an apply in flight",
			setup: func(t *testing.T, srv *downloadsTestServer) {
				srv.currentDownloadsRun = &downloadsRun{done: make(chan struct{}), progress: mover.Run[torrents.MoveEntry](&torrents.Executor{}, nil, nil, mover.Options{})}
				srv.currentDownloadsRun.active.Store(true)
			},
			want:    "an apply is running, and removals wait until it&#39;s finished",
			skipped: true,
		},
		{
			// Something could be mid-import, or its library folder shared.
			name:  "Radarr's queue unreadable",
			setup: func(t *testing.T, srv *downloadsTestServer) { srv.radarr.breakPath("/api/v3/queue") },
			want:  "GET /api/v3/queue: unexpected status 500",
		},
		{
			name:  "Radarr's library unreadable",
			setup: func(t *testing.T, srv *downloadsTestServer) { srv.radarr.breakPath("/api/v3/movie") },
			want:  "library, needed to be sure no download shares a folder with it",
		},
		{
			name:  "history unreadable",
			setup: func(t *testing.T, srv *downloadsTestServer) { srv.breakHistory(t) },
			want:  "parsing history",
		},
		{
			name: "a drive failing its check",
			setup: func(t *testing.T, srv *downloadsTestServer) {
				srv.cfg.Tiers[0].Paths = []string{filepath.Join(srv.dir, "unplugged")}
			},
			want: "storage unavailable",
		},
		{
			name: "qBittorrent no longer connected",
			setup: func(t *testing.T, srv *downloadsTestServer) {
				if err := srv.connStore.Delete("qbittorrent"); err != nil {
					t.Fatal(err)
				}
			},
			want: "download tiering needs qBittorrent connected",
		},
	} {
		t.Run(tt.name, func(t *testing.T) {
			srv := doneSeedingServer(t, config.RemovalRemove)
			apprise := newFakeApprise(t)
			if err := srv.connStore.Set("apprise", secrets.Connection{URL: apprise.URL}); err != nil {
				t.Fatal(err)
			}
			tt.setup(t, srv)
			untouched := func(when string) {
				t.Helper()
				for hash, name := range map[string]string{"aaa": "Old.ISO", "bbb": "Other.ISO"} {
					if srv.qb.torrent(hash).Hash == "" {
						t.Fatalf("%s: %s was removed", when, hash)
					}
					if _, err := os.Stat(filepath.Join(srv.seed, name)); err != nil {
						t.Fatalf("%s: %s's files: %v", when, hash, err)
					}
				}
			}

			if body := removeNow(t, srv); !strings.Contains(body, tt.want) {
				t.Errorf("page = %s, want %q", body, tt.want)
			}
			untouched("from the page")

			now := time.Now()
			srv.runScheduledExpireSeeds(now)
			untouched("scheduled")
			got := apprise.notifications()
			counted := srv.taskState(taskExpireSeeds).LastRan.Equal(now)
			if tt.skipped {
				if len(got) != 0 || counted {
					t.Errorf("want the tick skipped: notifications = %+v, counted = %v", got, counted)
				}
				return
			}
			if len(got) != 1 || got[0]["type"] != "failure" || !strings.Contains(got[0]["body"], tt.want) || !counted {
				t.Errorf("want one failure naming %q, counted: notifications = %+v, counted = %v", tt.want, got, counted)
			}
		})
	}
}

// TestDownloads_RemovalThatDoesntTake: a delete qBittorrent accepts but
// doesn't carry out is a failure - on the page, and in the scheduled run's
// notification - and never recorded as removed.
func TestDownloads_RemovalThatDoesntTake(t *testing.T) {
	srv := doneSeedingServer(t, config.RemovalRemove)
	srv.qb.mu.Lock()
	srv.qb.dropDeletes = true
	srv.qb.mu.Unlock()

	body := removeNow(t, srv)
	if !strings.Contains(body, "Removed 0 download(s)") || !strings.Contains(body, "2 couldn&#39;t be removed") || !strings.Contains(body, "qBittorrent still lists") {
		t.Fatalf("page:\n%s", body)
	}
	if strings.Contains(body, ">removed</span>") {
		t.Error("a removal that didn't happen was recorded")
	}

	apprise := newFakeApprise(t)
	if err := srv.connStore.Set("apprise", secrets.Connection{URL: apprise.URL}); err != nil {
		t.Fatal(err)
	}
	srv.cfg.Notifications.Verbose = true
	srv.runScheduledExpireSeeds(time.Now())
	got := apprise.notifications()
	if len(got) != 3 || got[0]["type"] != "warning" || !strings.Contains(got[0]["body"], "removed 0 download(s)") || !strings.Contains(got[0]["body"], "failed 2") || !strings.Contains(got[1]["title"], "Failed to remove a download") {
		t.Errorf("notifications = %+v, want a warning summary and, verbose, one per failure", got)
	}
}

// TestDownloads_ScheduledRunGuards: the scheduled move skips a tick while
// qBittorrent is moving something, and refuses - notified, counted - while
// a drive fails its check.
func TestDownloads_ScheduledRunGuards(t *testing.T) {
	srv := newDownloadsTestServer(t)
	apprise := newFakeApprise(t)
	if err := srv.connStore.Set("apprise", secrets.Connection{URL: apprise.URL}); err != nil {
		t.Fatal(err)
	}
	srv.qb.add(t, finishedDownload("aaa", "Linux.ISO", "manual", srv.ssd))
	srv.qb.add(t, fakeTorrent{Hash: "zzz", Name: "Elsewhere", Category: "other", SavePath: filepath.Join(srv.dir, "elsewhere"), State: "moving", Progress: 1})

	now := time.Now()
	srv.runScheduledDownloadsPlan(now)
	if got := apprise.notifications(); len(got) != 0 || !srv.taskState(taskRunTorrentPlan).LastRan.IsZero() {
		t.Fatalf("want the tick skipped while qBittorrent moves: notifications = %+v", got)
	}

	srv.qb.mu.Lock()
	for _, tor := range srv.qb.torrents {
		tor.State = "stalledUP"
	}
	srv.qb.mu.Unlock()
	srv.cfg.Tiers[1].Paths = []string{filepath.Join(srv.dir, "unplugged")}
	srv.runScheduledDownloadsPlan(now)
	got := apprise.notifications()
	if len(got) != 1 || !strings.Contains(got[0]["title"], "Scheduled downloads move refused") || !strings.Contains(got[0]["body"], "storage unavailable") || !srv.taskState(taskRunTorrentPlan).LastRan.Equal(now) {
		t.Errorf("want one refusal, counted: notifications = %+v", got)
	}
	if srv.qb.torrent("aaa").SavePath != srv.ssd {
		t.Error("nothing moves while a drive fails its check")
	}
}

// TestDownloads_ScheduledRunProblems: whatever stops the scheduled move is
// either gone by the next tick - so this one is skipped, neither counted
// nor notified - or needs someone to look, so it's both.
func TestDownloads_ScheduledRunProblems(t *testing.T) {
	for _, tt := range []struct {
		name  string
		setup func(t *testing.T, srv *downloadsTestServer)
		// wantBody is in the failure notification; empty means skipped.
		wantBody string
	}{
		{
			name:     "history unreadable",
			setup:    func(t *testing.T, srv *downloadsTestServer) { srv.breakHistory(t) },
			wantBody: "parsing history",
		},
		{
			name:     "Radarr's queue unreadable",
			setup:    func(t *testing.T, srv *downloadsTestServer) { srv.radarr.breakPath("/api/v3/queue") },
			wantBody: "reading radarr's queue",
		},
		{
			name:  "Radarr can't say whether it's moving anything",
			setup: func(t *testing.T, srv *downloadsTestServer) { srv.radarr.breakPath("/api/v3/command") },
		},
		{
			name:  "another apply holds the lock",
			setup: func(t *testing.T, srv *downloadsTestServer) { srv.holdLock(t) },
		},
	} {
		t.Run(tt.name, func(t *testing.T) {
			srv := newDownloadsTestServer(t)
			apprise := newFakeApprise(t)
			if err := srv.connStore.Set("apprise", secrets.Connection{URL: apprise.URL}); err != nil {
				t.Fatal(err)
			}
			srv.qb.add(t, finishedDownload("aaa", "Linux.ISO", "manual", srv.ssd))
			tt.setup(t, srv)

			now := time.Now()
			srv.runScheduledDownloadsPlan(now)
			if posts := srv.qb.postedPaths(); len(posts) != 0 {
				t.Errorf("qBittorrent was asked to do %v, want nothing", posts)
			}
			got := apprise.notifications()
			counted := srv.taskState(taskRunTorrentPlan).LastRan.Equal(now)
			if tt.wantBody == "" {
				if len(got) != 0 || counted {
					t.Errorf("want the tick skipped: notifications = %+v, counted = %v", got, counted)
				}
				return
			}
			if len(got) != 1 || got[0]["title"] != "Scheduled downloads move failed" || got[0]["type"] != "failure" || !strings.Contains(got[0]["body"], tt.wantBody) || !counted {
				t.Errorf("want one failure naming %q, counted: notifications = %+v, counted = %v", tt.wantBody, got, counted)
			}
		})
	}
}

// TestDownloads_ScheduledRunWarnings: what a plan warns about reaches the
// notification, whether or not anything moved.
func TestDownloads_ScheduledRunWarnings(t *testing.T) {
	srv := newDownloadsTestServer(t)
	apprise := newFakeApprise(t)
	if err := srv.connStore.Set("apprise", secrets.Connection{URL: apprise.URL}); err != nil {
		t.Fatal(err)
	}
	srv.cfg.Notifications.Verbose = true
	srv.qb.addFetching(t, srv.ssd)

	srv.runScheduledDownloadsPlan(time.Now())
	got := apprise.notifications()
	if len(got) != 1 || got[0]["title"] != "Scheduled downloads move: nothing to move" || got[0]["type"] != "warning" || !strings.Contains(got[0]["body"], "is held back on "+srv.ssd) {
		t.Fatalf("notifications = %+v, want one warning naming the space held back", got)
	}

	// Now a move and a relabel, both refused by qBittorrent.
	srv.qb.add(t, finishedDownload("aaa", "Linux.ISO", "manual", srv.ssd))
	srv.qb.add(t, finishedDownload("bbb", "Parked.ISO", "manual", srv.seed))
	srv.qb.mu.Lock()
	srv.qb.failMoves, srv.qb.failLabels = true, true
	srv.qb.mu.Unlock()
	srv.runScheduledDownloadsPlan(time.Now())
	waitDownloadsIdle(t, srv.Server)

	// The two folders share a disk, so the space is held back on both.
	got = waitForNotifications(t, apprise, 5)[1:]
	summary := got[0]
	if summary["title"] != "Scheduled downloads move finished" || summary["type"] != "warning" {
		t.Errorf("summary = %+v, want a warning", summary)
	}
	for _, want := range []string{"moved 0, failed 1", "Relabeled 0 of 1 download(s) already on seed storage. Failed: giving Parked.ISO", "2 warning(s), see the Downloads page"} {
		if !strings.Contains(summary["body"], want) {
			t.Errorf("summary = %q, want %q in it", summary["body"], want)
		}
	}
	if got[1]["title"] != "Failed to move Linux.ISO" || got[1]["type"] != "failure" || !strings.Contains(got[1]["body"], "Cannot make save path") {
		t.Errorf("move item = %+v, want the failure with qBittorrent's reason", got[1])
	}
	for _, item := range got[2:] {
		if item["title"] != "Downloads warning" || item["type"] != "warning" || !strings.Contains(item["body"], "is held back on") {
			t.Errorf("warning item = %+v", item)
		}
	}

	// The page says the same, until the result is old news.
	status := srv.currentDownloadsApplyStatus()
	if status.NoRun || status.MovedCount != 0 || status.FailedCount != 1 || !strings.Contains(status.Note, "Failed: giving Parked.ISO") {
		t.Errorf("status = %+v, want one failed move and the failed relabel noted", status)
	}
	old := finishedResultTTL
	finishedResultTTL = time.Millisecond
	t.Cleanup(func() { finishedResultTTL = old })
	time.Sleep(5 * time.Millisecond)
	if status := srv.currentDownloadsApplyStatus(); !status.NoRun {
		t.Errorf("status = %+v, want a result past its time hidden", status)
	}
}

func TestDownloadsRun_Note(t *testing.T) {
	run := &downloadsRun{}
	run.active.Store(true)
	if got := run.note(); got != "" {
		t.Errorf("note with nothing to relabel = %q, want none", got)
	}
	run.relabels = 2
	if got, want := run.note(), "Once the moves are done, 2 download(s) already on seed storage get the seed label."; got != want {
		t.Errorf("note while moving = %q, want %q", got, want)
	}
	run.relabeled, run.relabelEr = 1, []string{"first", "second"}
	if got, want := run.note(), "Relabeled 1 of 2 download(s) already on seed storage. Failed: first; second"; got != want {
		t.Errorf("note once relabeling = %q, want %q", got, want)
	}
}

// TestDownloads_PageSaysWhatsNotMoving: beside what's ready, the page
// accounts for the rest - when the next one settles, what's on seed storage
// but not relabeled, and the space downloads in progress will take.
func TestDownloads_PageSaysWhatsNotMoving(t *testing.T) {
	srv := newDownloadsTestServer(t)
	srv.cfg.Torrents.SettleDays = 1
	now := time.Now()
	finished := func(hash, name, savePath string, hoursAgo int) fakeTorrent {
		tor := finishedDownload(hash, name, "manual", savePath)
		tor.CompletionOn = now.Add(-time.Duration(hoursAgo) * time.Hour).Unix()
		return tor
	}
	srv.qb.add(t, finished("aaa", "Later.ISO", srv.ssd, 2))
	srv.qb.add(t, finished("bbb", "Next.ISO", srv.ssd, 20))
	srv.qb.add(t, finished("ccc", "Settled.ISO", srv.ssd, 30))
	undated := finished("ddd", "Undated.ISO", srv.ssd, 0)
	undated.CompletionOn = 0 // qBittorrent only knows how long it has seeded
	srv.qb.add(t, undated)
	parked := finished("eee", "Parked.ISO", srv.seed, 40)
	parked.AutoTMM = true
	srv.qb.add(t, parked)
	srv.qb.addFetching(t, srv.ssd)

	plan := srv.buildDownloadsPageData().Plan
	if plan.Error != "" {
		t.Fatal(plan.Error)
	}
	if want := (downloadCounts{Active: 1, Waiting: 2, Ready: 2, Parked: 1}); plan.Counts != want {
		t.Errorf("counts = %+v, want %+v", plan.Counts, want)
	}
	if want := now.Add(4 * time.Hour).Format("2006-01-02 15:04"); plan.NextSettled != want {
		t.Errorf("next settled = %q, want Next.ISO's %q", plan.NextSettled, want)
	}
	finishedAt := map[string]string{}
	for _, m := range plan.Moves {
		finishedAt[m.Name] = m.Finished
	}
	if finishedAt["Settled.ISO"] != "30 hours ago" || finishedAt["Undated.ISO"] != "-" {
		t.Errorf("moves finished = %v, want Settled.ISO 30 hours ago and Undated.ISO unknown", finishedAt)
	}
	if len(plan.Held) != 1 || plan.Held[0].Name != "Parked.ISO" || plan.Held[0].State != "on seed storage" || !strings.Contains(plan.Held[0].Reason, "not relabeled yet: Automatic Torrent Management is on") {
		t.Errorf("held = %+v, want Parked.ISO, saying why it isn't relabeled", plan.Held)
	}
	if len(plan.Usage) != 2 {
		t.Fatalf("usage = %+v, want a row for each folder", plan.Usage)
	}
	for _, row := range plan.Usage {
		if row.After <= row.Before {
			t.Errorf("usage = %+v, want the space still to be written counted", row)
		}
	}
	page := httptest.NewRecorder()
	srv.handleDownloadsPage(page, httptest.NewRequest(http.MethodGet, "/downloads", nil))
	for _, want := range []string{"The next one finishes settling at " + plan.NextSettled, "Projected usage", "on seed storage</span>"} {
		if !strings.Contains(page.Body.String(), want) {
			t.Errorf("page is missing %q", want)
		}
	}
}

// TestDownloads_RemovalKeepsWhatIsntImported: a download done seeding that
// its importer hasn't imported stays, and the page says so.
func TestDownloads_RemovalKeepsWhatIsntImported(t *testing.T) {
	srv := doneSeedingServer(t, config.RemovalRemove)
	srv.qb.add(t, finishedDownload("mmm", "Not.Imported", "movies", srv.seed))
	srv.qb.trackers["mmm"] = []string{"tracker.example.org"}
	if _, err := srv.scanTrackersNow(); err != nil {
		t.Fatal(err)
	}
	page := httptest.NewRecorder()
	srv.handleDownloadsPage(page, httptest.NewRequest(http.MethodGet, "/downloads", nil))
	if body := page.Body.String(); !strings.Contains(body, "Done, but kept") || !strings.Contains(body, "done seeding, but Radarr hasn&#39;t imported it yet") {
		t.Errorf("page should say why it's kept:\n%s", body)
	}
	if body := removeNow(t, srv); !strings.Contains(body, "Removed 2 download(s)") {
		t.Errorf("remove now:\n%s", body)
	}
	if srv.qb.torrent("mmm").Hash == "" {
		t.Error("Not.Imported was removed")
	}
}

// TestScheduledExpireSeeds_ReportThatCantBeMade: a report that couldn't
// check everything it needs is a failure, not an empty list.
func TestScheduledExpireSeeds_ReportThatCantBeMade(t *testing.T) {
	for _, path := range []string{"/api/v3/queue", "/api/v3/movie"} {
		srv := doneSeedingServer(t, config.RemovalReport)
		apprise := newFakeApprise(t)
		if err := srv.connStore.Set("apprise", secrets.Connection{URL: apprise.URL}); err != nil {
			t.Fatal(err)
		}
		srv.radarr.breakPath(path)
		now := time.Now()
		srv.runScheduledExpireSeeds(now)
		got := apprise.notifications()
		if len(got) != 1 || got[0]["title"] != "Checking finished seeds failed" || got[0]["type"] != "failure" || !strings.Contains(got[0]["body"], path) {
			t.Errorf("%s failing: notifications = %+v, want one failure naming it", path, got)
		}
		if !srv.taskState(taskExpireSeeds).LastRan.Equal(now) {
			t.Errorf("%s failing: the run should count", path)
		}
	}
}

// TestTick_ScansTrackersThenRemovesFinishedSeeds: with both due at once,
// the scan goes first, so what it finds decides what's done seeding.
func TestTick_ScansTrackersThenRemovesFinishedSeeds(t *testing.T) {
	srv := newDownloadsTestServer(t)
	apprise := newFakeApprise(t)
	if err := srv.connStore.Set("apprise", secrets.Connection{URL: apprise.URL}); err != nil {
		t.Fatal(err)
	}
	zero := 0
	srv.cfg.Torrents.Seeding = config.SeedingConfig{MinSeedDays: 1, GraceDays: &zero}
	srv.cfg.Torrents.Removal = config.RemovalConfig{Mode: config.RemovalRemove}
	hourly := scheduler.Schedule{Enabled: true, Unit: scheduler.Hourly, Every: 1}
	srv.cfg.Scheduler.ScanTrackers, srv.cfg.Scheduler.ExpireSeeds = hourly, hourly
	srv.qb.add(t, finishedDownload("aaa", "Old.ISO", "seed", srv.seed))
	srv.qb.trackers["aaa"] = []string{"tracker.example.org"}

	now := time.Now()
	srv.tick(now)
	got := apprise.notifications()
	if len(got) != 2 || got[0]["title"] != "Tracker scan finished" || got[1]["title"] != "Scheduled removal of finished seeds" || !strings.Contains(got[1]["body"], "removed 1 download(s)") {
		t.Fatalf("notifications = %+v, want the scan, then the removal", got)
	}
	for _, task := range []string{taskScanTrackers, taskExpireSeeds} {
		if !srv.taskState(task).LastRan.Equal(now) {
			t.Errorf("%s should be recorded as run", task)
		}
	}
}

// TestDownloads_ApplyStartRefusals: anything that keeps a plan from being
// carried out safely stops Move before qBittorrent is asked for anything,
// and the page says what it was.
func TestDownloads_ApplyStartRefusals(t *testing.T) {
	for _, tt := range []struct {
		name  string
		setup func(t *testing.T, srv *downloadsTestServer)
		want  string
	}{
		{
			name:  "history unreadable",
			setup: func(t *testing.T, srv *downloadsTestServer) { srv.breakHistory(t) },
			want:  "parsing history",
		},
		{
			name:  "Radarr's queue unreadable",
			setup: func(t *testing.T, srv *downloadsTestServer) { srv.radarr.breakPath("/api/v3/queue") },
			want:  "GET /api/v3/queue: unexpected status 500",
		},
		{
			name:  "Radarr can't say whether it's moving anything",
			setup: func(t *testing.T, srv *downloadsTestServer) { srv.radarr.breakPath("/api/v3/command") },
			want:  "checking radarr for in-flight moves",
		},
		{
			name: "a drive failing its check",
			setup: func(t *testing.T, srv *downloadsTestServer) {
				srv.cfg.Tiers[1].Paths = append(srv.cfg.Tiers[1].Paths, filepath.Join(srv.dir, "unplugged"))
			},
			want: "storage unavailable",
		},
		{
			name:  "another apply holds the lock",
			setup: func(t *testing.T, srv *downloadsTestServer) { srv.holdLock(t) },
			want:  "another apply is already running",
		},
	} {
		t.Run(tt.name, func(t *testing.T) {
			srv := newDownloadsTestServer(t)
			srv.qb.add(t, finishedDownload("aaa", "Linux.ISO", "manual", srv.ssd))
			tt.setup(t, srv)

			rec := serveForm(srv.handleDownloadsApplyStart, "/downloads/apply", nil)
			if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), tt.want) || strings.Contains(rec.Body.String(), "Move these downloads") {
				t.Errorf("apply = %d, want no plan and %q:\n%s", rec.Code, tt.want, rec.Body.String())
			}
			if posts := srv.qb.postedPaths(); len(posts) != 0 || srv.currentDownloadsRun != nil {
				t.Errorf("a run started anyway: posts %v", posts)
			}
		})
	}
}

// TestDownloads_PageShowsWhyThereIsNoPlan: the page itself opens either
// way, with the reason where the plan would be.
func TestDownloads_PageShowsWhyThereIsNoPlan(t *testing.T) {
	for want, breakIt := range map[string]func(srv *downloadsTestServer){
		"parsing history":                          func(srv *downloadsTestServer) { srv.breakHistory(t) },
		"GET /api/v3/queue: unexpected status 500": func(srv *downloadsTestServer) { srv.radarr.breakPath("/api/v3/queue") },
	} {
		srv := newDownloadsTestServer(t)
		srv.qb.add(t, finishedDownload("aaa", "Linux.ISO", "manual", srv.ssd))
		breakIt(srv)
		page := httptest.NewRecorder()
		srv.handleDownloadsPage(page, httptest.NewRequest(http.MethodGet, "/downloads", nil))
		if body := page.Body.String(); page.Code != http.StatusOK || !strings.Contains(body, want) || strings.Contains(body, "Move these downloads") {
			t.Errorf("page = %d, want no plan and %q:\n%s", page.Code, want, body)
		}
	}
}

// TestDownloads_ApplyStartEdges: Move with nothing to move, or while a run
// is going, goes back to the page and starts nothing; with qBittorrent
// unreachable or not set up, the page says what's wrong.
func TestDownloads_ApplyStartEdges(t *testing.T) {
	srv := newDownloadsTestServer(t)
	if rec := serveForm(srv.handleDownloadsApplyStart, "/downloads/apply", nil); rec.Code != http.StatusSeeOther {
		t.Errorf("nothing to move: %d, want back to the page", rec.Code)
	}

	srv.qb.add(t, finishedDownload("aaa", "Linux.ISO", "manual", srv.ssd))
	srv.currentDownloadsRun = &downloadsRun{done: make(chan struct{}), progress: mover.Run[torrents.MoveEntry](&torrents.Executor{}, nil, nil, mover.Options{})}
	srv.currentDownloadsRun.active.Store(true)
	rec := serveForm(srv.handleDownloadsApplyStart, "/downloads/apply", nil)
	srv.currentDownloadsRun = nil
	if rec.Code != http.StatusSeeOther || len(srv.qb.postedPaths()) != 0 {
		t.Errorf("a run in flight: %d, posts %v; want back to the page, nothing asked", rec.Code, srv.qb.postedPaths())
	}

	if err := srv.connStore.Set("qbittorrent", secrets.Connection{URL: "http://127.0.0.1:1"}); err != nil {
		t.Fatal(err)
	}
	if rec := serveForm(srv.handleDownloadsApplyStart, "/downloads/apply", nil); !strings.Contains(rec.Body.String(), "listing qBittorrent&#39;s downloads") {
		t.Errorf("qBittorrent unreachable:\n%s", rec.Body.String())
	}
	if err := srv.connStore.Delete("qbittorrent"); err != nil {
		t.Fatal(err)
	}
	if rec := serveForm(srv.handleDownloadsApplyStart, "/downloads/apply", nil); !strings.Contains(rec.Body.String(), "download tiering needs qBittorrent connected") {
		t.Errorf("qBittorrent not set up:\n%s", rec.Body.String())
	}
}
