package main

import (
	"errors"
	"image"
	"syscall"
	"unsafe"
)

// Screen capture through plain GDI. It uses only the standard library so the
// server needs no new dependencies.

var (
	user32 = syscall.NewLazyDLL("user32.dll")
	gdi32  = syscall.NewLazyDLL("gdi32.dll")

	procSetProcessDPIAware = user32.NewProc("SetProcessDPIAware")
	procGetSystemMetrics   = user32.NewProc("GetSystemMetrics")
	procGetDC              = user32.NewProc("GetDC")
	procReleaseDC          = user32.NewProc("ReleaseDC")

	procCreateCompatibleDC = gdi32.NewProc("CreateCompatibleDC")
	procCreateDIBSection   = gdi32.NewProc("CreateDIBSection")
	procSelectObject       = gdi32.NewProc("SelectObject")
	procDeleteObject       = gdi32.NewProc("DeleteObject")
	procDeleteDC           = gdi32.NewProc("DeleteDC")
	procStretchBlt         = gdi32.NewProc("StretchBlt")
	procSetStretchBltMode  = gdi32.NewProc("SetStretchBltMode")
)

const (
	smXVirtualScreen = 76
	smYVirtualScreen = 77

	srcCopy    = 0x00CC0020
	captureBlt = 0x40000000 // include layered / transparent windows
	halftone   = 4
)

type bitmapInfoHeader struct {
	Size          uint32
	Width         int32
	Height        int32
	Planes        uint16
	BitCount      uint16
	Compression   uint32
	SizeImage     uint32
	XPelsPerMeter int32
	YPelsPerMeter int32
	ClrUsed       uint32
	ClrImportant  uint32
}

// virtualScreenOrigin is the top-left corner of the whole desktop, which can
// be negative when a monitor sits left of or above the primary one.
func virtualScreenOrigin() (int, int) {
	// Without this Windows hands us scaled (virtualized) coordinates.
	procSetProcessDPIAware.Call()
	x, _, _ := procGetSystemMetrics.Call(smXVirtualScreen)
	y, _, _ := procGetSystemMetrics.Call(smYVirtualScreen)
	return int(int32(x)), int(int32(y))
}

type screenCapturer struct {
	screenDC uintptr
	memDC    uintptr
	bitmap   uintptr
	oldObj   uintptr
	bits     unsafe.Pointer

	srcX, srcY, srcW, srcH int
	dstW, dstH             int
}

// newCapturer grabs the rectangle (srcX, srcY, srcW, srcH) of the desktop and
// scales it to dstW x dstH.
func newCapturer(srcX, srcY, srcW, srcH, dstW, dstH int) (*screenCapturer, error) {
	if srcW <= 0 || srcH <= 0 || dstW <= 0 || dstH <= 0 {
		return nil, errors.New("invalid capture size")
	}

	screenDC, _, _ := procGetDC.Call(0)
	if screenDC == 0 {
		return nil, errors.New("GetDC failed")
	}
	memDC, _, _ := procCreateCompatibleDC.Call(screenDC)
	if memDC == 0 {
		procReleaseDC.Call(0, screenDC)
		return nil, errors.New("CreateCompatibleDC failed")
	}

	header := bitmapInfoHeader{
		Width:    int32(dstW),
		Height:   -int32(dstH), // negative = top-down rows
		Planes:   1,
		BitCount: 32,
	}
	header.Size = uint32(unsafe.Sizeof(header))

	c := &screenCapturer{
		screenDC: screenDC,
		memDC:    memDC,
		srcX:     srcX, srcY: srcY, srcW: srcW, srcH: srcH,
		dstW: dstW, dstH: dstH,
	}

	bitmap, _, _ := procCreateDIBSection.Call(
		memDC,
		uintptr(unsafe.Pointer(&header)),
		0, // DIB_RGB_COLORS
		uintptr(unsafe.Pointer(&c.bits)),
		0, 0,
	)
	if bitmap == 0 || c.bits == nil {
		c.close()
		return nil, errors.New("CreateDIBSection failed")
	}
	c.bitmap = bitmap
	c.oldObj, _, _ = procSelectObject.Call(memDC, bitmap)
	procSetStretchBltMode.Call(memDC, halftone)
	return c, nil
}

// grab copies the current screen contents into img (RGBA, dstW x dstH).
func (c *screenCapturer) grab(img *image.RGBA) error {
	ok, _, _ := procStretchBlt.Call(
		c.memDC, 0, 0, uintptr(c.dstW), uintptr(c.dstH),
		c.screenDC, uintptr(c.srcX), uintptr(c.srcY), uintptr(c.srcW), uintptr(c.srcH),
		srcCopy|captureBlt,
	)
	if ok == 0 {
		return errors.New("StretchBlt failed")
	}

	n := c.dstW * c.dstH * 4
	if len(img.Pix) < n {
		return errors.New("image buffer too small")
	}
	src := unsafe.Slice((*byte)(c.bits), n)
	dst := img.Pix[:n]
	// GDI gives BGRA; image.RGBA wants RGBA with opaque alpha.
	for i := 0; i < n; i += 4 {
		dst[i] = src[i+2]
		dst[i+1] = src[i+1]
		dst[i+2] = src[i]
		dst[i+3] = 255
	}
	return nil
}

func (c *screenCapturer) close() {
	if c.memDC != 0 {
		if c.oldObj != 0 {
			procSelectObject.Call(c.memDC, c.oldObj)
		}
		if c.bitmap != 0 {
			procDeleteObject.Call(c.bitmap)
		}
		procDeleteDC.Call(c.memDC)
	}
	if c.screenDC != 0 {
		procReleaseDC.Call(0, c.screenDC)
	}
	c.memDC, c.bitmap, c.screenDC = 0, 0, 0
}
