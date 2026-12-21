package pointer

import (
	"github.com/Teages/go-vdigi"
)

// Client coordinates and tilt are normalised to this range.
const (
	axisMax     = 32767
	tiltMaxDeg  = 90
	pressureMax = 8192
)

type AbsPointer struct {
	screenId int
	device   *vdigi.Pointer

	X        int32
	Y        int32
	Pressure uint32
	TiltX    int32
	TiltY    int32
}

func (p *AbsPointer) getScreenSize() (int32, int32) {
	screen, err := vdigi.GetScreens().GetScreen(p.screenId)
	if err != nil {
		return 1, 1
	}
	return int32(screen.Width), int32(screen.Height)
}

// Create builds a virtual pen bound to the given screen. It returns an error
// instead of a nil device so a bad screen uid can never crash the server.
func Create(screenUid string) (*AbsPointer, error) {
	screenId, err := vdigi.GetScreens().GetScreenIdByUid(screenUid)
	if err != nil {
		return nil, err
	}
	device, err := vdigi.CreatePointerForScreen(screenId)
	if err != nil {
		return nil, err
	}
	return &AbsPointer{screenId: screenId, device: device}, nil
}

func clamp(v, lo, hi int32) int32 {
	if v < lo {
		return lo
	}
	if v > hi {
		return hi
	}
	return v
}

func (p *AbsPointer) Update() error {
	width, height := p.getScreenSize()

	// Map 0..32767 onto the last addressable pixel (width-1), never past it.
	x := clamp(p.X, 0, axisMax) * (width - 1) / axisMax
	y := clamp(p.Y, 0, axisMax) * (height - 1) / axisMax

	// Tilt arrives as -32767..32767 meaning -90..90 degrees. The previous code
	// divided in the wrong order with integers, so tilt was always 0.
	tiltX := clamp(p.TiltX, -axisMax, axisMax) * tiltMaxDeg / axisMax
	tiltY := clamp(p.TiltY, -axisMax, axisMax) * tiltMaxDeg / axisMax

	pressure := p.Pressure
	if pressure > pressureMax {
		pressure = pressureMax
	}
	return p.device.UpdateWithTilt(x, y, pressure, tiltX, tiltY)
}

func (p *AbsPointer) Destroy() {
	if p.device != nil {
		p.device.Destroy()
	}
}
