package main

import (
	"encoding/json"
	"flag"
	"fmt"
	"net/http"

	"github.com/Teages/go-vdigi"
	"github.com/Teages/vTablet/internal/logger"
	"golang.org/x/net/websocket"
)

// Hosts allowed to open a pointer socket (matched against the Origin header).
var allowedOrigins = map[string]bool{
	"localhost:23052":    true,
	"vtablet.teages.xyz": true,
}

type ScreenData struct {
	Uid    string `json:"uid"`
	Path   string `json:"path"`
	Width  int    `json:"width"`
	Height int    `json:"height"`
}

func initWebServices(port int) {
	addr := flag.String("addr", fmt.Sprintf("0.0.0.0:%d", port), "http service address")
	flag.Parse()

	http.HandleFunc("/", clientPage)
	http.HandleFunc("/connect", connecter)

	screens := vdigi.GetScreens()
	for i := 0; i < screens.GetScreenCount(); i++ {
		screen, err := screens.GetScreen(i)
		if logger.Catch(err) {
			continue
		}
		http.Handle(fmt.Sprintf("/digi/%s", screen.Uid), connectFactory(screen.Uid))
		http.Handle(fmt.Sprintf("/stream/%s", screen.Uid), streamFactory(screen.Uid))
	}

	logger.Log("Listening on %s", *addr)
	logger.Catch(http.ListenAndServe(*addr, nil))
}

func connecter(w http.ResponseWriter, r *http.Request) {
	w.Header().Set("Content-Type", "application/json")
	w.Header().Set("Access-Control-Allow-Origin", "https://vtablet.teages.xyz")

	// Always an array (never JSON null) so clients can iterate safely.
	ans := []ScreenData{}
	screens := vdigi.GetScreens()
	for i := 0; i < screens.GetScreenCount(); i++ {
		screen, err := screens.GetScreen(i)
		if err != nil {
			continue
		}
		ans = append(ans, ScreenData{
			Uid:    screen.Uid,
			Path:   fmt.Sprintf("/digi/%s", screen.Uid),
			Width:  screen.Width,
			Height: screen.Height,
		})
	}
	w.WriteHeader(http.StatusOK)
	logger.Catch(json.NewEncoder(w).Encode(ans))
}

func originAllowed(c *websocket.Conn) bool {
	origin := c.Config().Origin
	// A missing Origin used to panic with a nil dereference.
	return origin != nil && allowedOrigins[origin.Host]
}

func connectFactory(screenUid string) websocket.Handler {
	return websocket.Handler(func(c *websocket.Conn) {
		if !originAllowed(c) {
			c.Close()
			return
		}
		pointerServices(screenUid, c)
	})
}

func clientPage(w http.ResponseWriter, r *http.Request) {
	http.Redirect(w, r, "https://vtablet.teages.xyz", http.StatusFound)
}
