package webui

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/vocoder/coldarr/internal/model"
)

func TestDashboardTemplate_ShowsEffectiveHotCeiling(t *testing.T) {
	pages, err := parseTemplates()
	if err != nil {
		t.Fatalf("parseTemplates: %v", err)
	}
	defaultTier := model.Tier{Role: model.RoleHot}
	overrideTier := model.Tier{Role: model.RoleHot, MaxUsedPercent: 99}
	defaultRow := dashboardTierRow(defaultTier, "/hot-default")
	defaultRow.TierName = "default"
	defaultRow.Available = true
	overrideRow := dashboardTierRow(overrideTier, "/hot-override")
	overrideRow.TierName = "override"
	overrideRow.Available = true
	data := dashboardData{Title: "Dashboard", Rows: []tierRow{
		defaultRow,
		overrideRow,
	}}

	s := &Server{pages: pages}
	rec := httptest.NewRecorder()
	s.render(rec, "dashboard", data)
	page := rec.Body.String()
	if !strings.Contains(page, "reclaim max 97.0% (default)") {
		t.Fatalf("dashboard does not show the effective default hot ceiling: %s", page)
	}
	if !strings.Contains(page, "reclaim max 99.0% (configured)") {
		t.Fatalf("dashboard does not distinguish an explicit hot ceiling: %s", page)
	}
}

func TestDashboardHotUsageAboveReclaimMaxIsNotAnError(t *testing.T) {
	row := dashboardTierRow(model.Tier{Role: model.RoleHot}, "/hot")
	row.UsedPercent = 98.6
	if usagePastHardLimit(row) {
		t.Fatal("hot usage above the reclaim admission limit is valid runoff, not an over-max error")
	}
}

// TestDashboard_ReportsEachTierPathAndLibraryCounts renders the dashboard
// against real tier directories and a fake Radarr: each configured path gets
// its own row - a missing one marked unavailable with the reason - paths on
// one disk share a link color, and the library is counted by decision.
func TestDashboard_ReportsEachTierPathAndLibraryCounts(t *testing.T) {
	dir, hotDir, coldDir := testTierDirs(t)
	radarr := newFakeRadarr(t, hotDir)
	srv := newTestServer(t, dir, hotDir, coldDir, radarr.URL, "", false)
	unplugged := filepath.Join(dir, "unplugged")
	srv.cfg.Tiers = append(srv.cfg.Tiers, model.Tier{
		Name: "sat1", Role: model.RoleCold, Paths: []string{unplugged}, Media: []model.MediaType{model.Movie},
		MaxUsedPercent: 95, TargetUsedPercent: 90,
	})

	rec := httptest.NewRecorder()
	srv.handleDashboard(rec, httptest.NewRequest(http.MethodGet, "/", nil))
	body := rec.Body.String()
	if rec.Code != http.StatusOK {
		t.Fatalf("GET / = %d, want 200", rec.Code)
	}

	for _, want := range []string{
		`<div class="value">1</div><div class="label">library items</div>`,
		`<div class="value">1</div><div class="label">cold candidates</div>`,
		"Quality-cutoff status has never been scanned",
		"path " + unplugged + " does not exist - is the drive mounted?",
	} {
		if !strings.Contains(body, want) {
			t.Errorf("dashboard is missing %q", want)
		}
	}
	// hot1 and cold1 sit on the same temp filesystem, so both rows carry the
	// first shared-disk color; the unplugged path has no disk to share.
	if n := strings.Count(body, "tier-link tier-link-1"); n != 2 {
		t.Errorf("rows colored as sharing a disk = %d, want 2 (hot1 and cold1)", n)
	}
	if strings.Count(body, "connected") != 1 || strings.Count(body, "not configured") != 2 {
		t.Errorf("expected Radarr connected and Sonarr/Jellyfin not configured:\n%s", body)
	}
}

// TestDashboard_CountsEachDecision: every library item lands in exactly one
// of the dashboard's counts, by what the policy makes of it.
func TestDashboard_CountsEachDecision(t *testing.T) {
	dir, hotDir, coldDir := testTierDirs(t)
	radarr := radarrWith(t, newFakeRadarr(t, hotDir), map[string]http.HandlerFunc{
		"GET /api/v3/movie": func(w http.ResponseWriter, r *http.Request) {
			movie := func(id int, title string, hasFile bool, tags ...int) map[string]any {
				return map[string]any{
					"id": id, "title": title, "path": filepath.Join(hotDir, title), "rootFolderPath": hotDir, "qualityProfileId": 1,
					"monitored": true, "hasFile": hasFile, "added": "2020-01-01T00:00:00Z", "tags": append([]int{}, tags...), "sizeOnDisk": 5_000_000,
				}
			}
			_ = json.NewEncoder(w).Encode([]map[string]any{
				movie(1, "Old", true),
				movie(2, "Not Downloaded", false),
				movie(3, "Pinned", true, 7), movie(4, "Pinned Too", true, 7), movie(5, "Also Pinned", true, 7),
			})
		},
		"GET /api/v3/tag": func(w http.ResponseWriter, r *http.Request) {
			_, _ = w.Write([]byte(`[{"id": 7, "label": "keep"}]`))
		},
	})
	srv := newTestServer(t, dir, hotDir, coldDir, radarr.URL, "", false)
	srv.cfg.Policy.NeverMoveTags = []string{"keep"}

	rec := httptest.NewRecorder()
	srv.handleDashboard(rec, httptest.NewRequest(http.MethodGet, "/", nil))
	body := rec.Body.String()
	for label, want := range map[string]int{"library items": 5, "protected": 3, "hot": 1, "cold candidates": 1} {
		if !strings.Contains(body, fmt.Sprintf(`<div class="value">%d</div><div class="label">%s</div>`, want, label)) {
			t.Errorf("want %d %s:\n%s", want, label, body)
		}
	}
}

func TestDashboard_ShowsWhyTheLibraryCouldNotBeRead(t *testing.T) {
	t.Run("arr app failing", func(t *testing.T) {
		dir, hotDir, coldDir := testTierDirs(t)
		failing := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			http.Error(w, "boom", http.StatusInternalServerError)
		}))
		t.Cleanup(failing.Close)
		srv := newTestServer(t, dir, hotDir, coldDir, failing.URL, "", false)

		rec := httptest.NewRecorder()
		srv.handleDashboard(rec, httptest.NewRequest(http.MethodGet, "/", nil))
		if !strings.Contains(rec.Body.String(), "fetching movies from radarr") {
			t.Fatalf("dashboard should explain the failed fetch:\n%s", rec.Body.String())
		}
	})

	t.Run("unreadable history", func(t *testing.T) {
		dir, hotDir, coldDir := testTierDirs(t)
		srv := newTestServer(t, dir, hotDir, coldDir, "", "", false)
		if err := os.WriteFile(srv.cfg.History.Path, []byte("{"), 0o600); err != nil {
			t.Fatal(err)
		}

		rec := httptest.NewRecorder()
		srv.handleDashboard(rec, httptest.NewRequest(http.MethodGet, "/", nil))
		if !strings.Contains(rec.Body.String(), "parsing history") {
			t.Fatalf("dashboard should explain the unreadable history:\n%s", rec.Body.String())
		}
	})
}

// TestDashboard_Downloads: with download tiering set up, the dashboard sums
// up the downloads and lists qBittorrent; seed storage that ignored content
// alone fills past its max is flagged as such. A downloads-only install
// shows no library counts.
func TestDashboard_Downloads(t *testing.T) {
	srv := newDownloadsTestServer(t)
	srv.qb.add(t, finishedDownload("a1", "Ready.ISO", "manual", srv.ssd))
	recent := finishedDownload("a2", "Fresh.ISO", "manual", srv.ssd)
	recent.CompletionOn = time.Now().Unix()
	srv.qb.add(t, recent)
	srv.qb.add(t, finishedDownload("a3", "Parked", "seed", srv.seed))
	srv.qb.add(t, finishedDownload("a4", "Unimported", "movies", srv.ssd))
	srv.qb.add(t, fakeTorrent{Hash: "a5", Name: "Partial", Category: "manual", SavePath: srv.ssd, State: "downloading", Progress: 0.5, AmountLeft: 100})

	rec := httptest.NewRecorder()
	srv.handleDashboard(rec, httptest.NewRequest(http.MethodGet, "/", nil))
	body := rec.Body.String()
	for _, want := range []string{"qBittorrent", "ready to move", "on seed storage", "held back"} {
		if !strings.Contains(body, want) {
			t.Errorf("dashboard is missing %q", want)
		}
	}
	if strings.Contains(body, "library items") {
		t.Error("a downloads-only install shows no library counts")
	}
	if strings.Contains(body, "full of content Coldarr can't move") {
		t.Error("seed storage holding only Coldarr's downloads isn't wedged")
	}

	// Seed storage capped below what's already there, with none of it
	// Coldarr's to move.
	srv.cfg.Tiers[1].MaxUsedPercent = 0.0001
	srv.cfg.Tiers[1].TargetUsedPercent = 0.0001
	rec = httptest.NewRecorder()
	srv.handleDashboard(rec, httptest.NewRequest(http.MethodGet, "/", nil))
	if !strings.Contains(rec.Body.String(), "full of content Coldarr can't move") {
		t.Errorf("seed storage full of unmanaged content should be flagged:\n%s", rec.Body.String())
	}

	// qBittorrent down: the rest of the dashboard still shows.
	srv.qb.Close()
	rec = httptest.NewRecorder()
	srv.handleDashboard(rec, httptest.NewRequest(http.MethodGet, "/", nil))
	if !strings.Contains(rec.Body.String(), "Couldn&#39;t read downloads") || !strings.Contains(rec.Body.String(), "Storage tiers") {
		t.Errorf("a qBittorrent failure should be a warning on an otherwise working dashboard:\n%s", rec.Body.String())
	}
}
