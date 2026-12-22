package main

import (
	"bytes"
	"image"
	"image/jpeg"
	"strconv"
	"time"

	"github.com/Teages/go-vdigi"
	"github.com/Teages/vTablet/internal/logger"
	"golang.org/x/net/websocket"
)

// monitorOrigin recovers a monitor's top-left corner from its uid. go-vdigi
// builds the uid as two zero-padded 3-digit hex numbers (x then y), measured
// from the top-left of the whole desktop.
func monitorOrigin(uid string) (int, int, bool) {
	if len(uid) != 6 {
		return 0, 0, false
	}
	x, err1 := strconv.ParseInt(uid[:3], 16, 32)
	y, err2 := strconv.ParseInt(uid[3:], 16, 32)
	if err1 != nil || err2 != nil {
		return 0, 0, false
	}
	return int(x), int(y), true
}

func queryInt(c *websocket.Conn, key string, def, lo, hi int) int {
	v, err := strconv.Atoi(c.Request().URL.Query().Get(key))
	if err != nil {
		return def
	}
	if v < lo {
		return lo
	}
	if v > hi {
		return hi
	}
	return v
}

// streamFactory serves JPEG frames of one monitor over a WebSocket. Each
// binary message is a complete JPEG.
//
//	/stream/<uid>?w=1280&q=60&fps=30
func streamFactory(screenUid string) websocket.Handler {
	return websocket.Handler(func(c *websocket.Conn) {
		defer c.Close()
		if !originAllowed(c) {
			return
		}

		screenId, err := vdigi.GetScreens().GetScreenIdByUid(screenUid)
		if logger.Catch(err) {
			return
		}
		screen, err := vdigi.GetScreens().GetScreen(screenId)
		if logger.Catch(err) {
			return
		}

		offX, offY, ok := monitorOrigin(screenUid)
		if !ok {
			logger.Error("cannot read monitor origin from uid %q", screenUid)
			return
		}
		virtX, virtY := virtualScreenOrigin()

		width := queryInt(c, "w", 1280, 320, 3840)
		quality := queryInt(c, "q", 60, 20, 90)
		fps := queryInt(c, "fps", 30, 5, 60)
		if width > screen.Width {
			width = screen.Width // never upscale
		}
		height := width * screen.Height / screen.Width

		capturer, err := newCapturer(
			virtX+offX, virtY+offY, screen.Width, screen.Height, width, height,
		)
		if logger.Catch(err) {
			return
		}
		defer capturer.close()

		// The client never sends anything; reading just tells us it left.
		gone := make(chan struct{})
		go func() {
			defer close(gone)
			buf := make([]byte, 64)
			for {
				if _, rerr := c.Read(buf); rerr != nil {
					return
				}
			}
		}()

		img := image.NewRGBA(image.Rect(0, 0, width, height))
		var encoded bytes.Buffer
		opts := &jpeg.Options{Quality: quality}

		ticker := time.NewTicker(time.Second / time.Duration(fps))
		defer ticker.Stop()

		for {
			select {
			case <-gone:
				return
			case <-ticker.C:
			}

			if logger.Catch(capturer.grab(img)) {
				return
			}
			encoded.Reset()
			if logger.Catch(jpeg.Encode(&encoded, img, opts)) {
				return
			}

			// A stuck client must not hold the capture loop forever.
			_ = c.SetWriteDeadline(time.Now().Add(2 * time.Second))
			if logger.Catch(websocket.Message.Send(c, encoded.Bytes())) {
				return
			}
		}
	})
}
