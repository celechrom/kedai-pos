# Receipt printers and cash drawers

The Sini Mart till can print receipts straight to a thermal receipt printer and open the cash drawer,
without installing anything. It talks the ESC/POS printer language from the browser
(`static/escpos.js`, available to the page as `window.SMPrint`).

When the browser can't do that (for example on an iPhone or iPad), receipts open in the normal print
dialog instead, the same way they always have.

> **Status:** this was built and tested against simulated printers only. No real printer, drawer
> or phone has been tried yet. Treat the first week in a shop as a field test and report what you find.

## What works where

| Device and browser | Bluetooth (BLE) | USB | Serial (USB COM port or classic Bluetooth) |
|---|---|---|---|
| Chrome or Edge on Windows, macOS, ChromeOS | yes | yes | yes |
| Chrome or Edge on Linux | may need a flag (see below) | yes, after a udev rule | yes |
| Chrome on Android | yes | yes, with a USB OTG cable | only if your Chrome version shows the Serial button |
| **iPhone and iPad (Safari, Chrome, any browser)** | **no** | **no** | **no** |
| Safari on a Mac, Firefox | no | no | no |

- **iPhone and iPad have none of these browser features.** Apple doesn't allow them, and every browser on
  iOS/iPadOS uses Safari's engine. On an iPad till, receipts open in the print dialog, so use an AirPrint
  printer. A cash drawer can't be opened from an iPad.
- The till must be opened over **https** (or `localhost`). The browser hides these features on plain http.
- The setup panel only shows buttons for the connection types the browser supports.

## Which printers

Any thermal receipt printer that speaks **ESC/POS** should work, in **58 mm** (32 characters per line)
or **80 mm** (48 characters per line) paper. That covers most Epson TM models, Xprinter, Rongta, HPRT,
GOOJPRT and the many unbranded "POS-58" and "POS-80" printers sold in Malaysia.

These won't work:

- Star printers set to "Star Line mode". Switch them to ESC/POS emulation, using Star's utility or the DIP switches.
- "Cat" and label mini-printers, which use their own protocol.
- Printers built into Android POS terminals (Sunmi, iMin and others). The browser can't reach them.
  Use the print dialog, or the vendor's print service if it offers one.

### What gets printed

- **Text:** only plain Latin letters, digits and punctuation. Curly quotes, ×, –, …, accented letters
  and similar characters are converted (for example `“Kopi” × 2 – café` prints as `"Kopi" x 2 - cafe`).
  **Chinese, Tamil and other scripts print as `?`.** If your item names are in those scripts, either add
  a romanised name or keep using the print dialog.
- **E-invoice QR code:** printed when the shop has an e-invoice link. The link is also printed as text
  underneath, for printers without QR support (some very cheap ones print nothing where the QR code
  should be). Cancelled receipts get no QR code.
- **Cutting:** after the receipt, the paper feeds 4 lines and the printer makes a partial cut. Printers
  without a cutter (most 58 mm ones) ignore the cut, so tear the paper off by hand.

### Cash drawer

Plug the drawer's RJ11/RJ12 cable into the printer's **DK** (drawer kick) port, not into a phone or
network socket. The till sends the standard pulse on **pin 2** (`ESC p 0 25 250`). Drawers wired to
pin 5 won't open. Most drawers sold with receipt printers use pin 2. A 24 V drawer needs a printer that
supplies 24 V.

## Connecting a printer

Open the printer setup panel on the till (where the lead puts it, for example under the till's
settings). Then:

1. Turn the printer on and load paper (the shiny, heat-sensitive side faces the print head).
2. Press **Connect Bluetooth**, **Connect USB** or **Connect Serial port**, pick the printer in the
   browser's list, and allow access.
3. Choose the **paper width** (58 or 80 mm) and press **Test print**. You should get a page with a
   numbered ruler that fills exactly one line, a sample item, and a QR code.
4. Optionally tick **Print the receipt after each sale** and **Open the cash drawer on cash sales**.

The till remembers the printer on this device. Next time it reconnects by itself, without asking,
as long as the browser still has permission. **Disconnect** makes it forget the printer.

### Bluetooth (BLE)

- Don't pair BLE printers in the phone's or computer's Bluetooth settings. Pick the printer directly
  in the browser's list.
- Many cheap "Bluetooth" printers are **classic Bluetooth only** and never show up in the list. On a
  computer, pair the printer in the system Bluetooth settings (PIN is usually `0000` or `1234`), then use
  **Connect Serial port** and pick it there. On Android, a classic-only printer works only if Chrome
  shows the Serial button. Otherwise, use a BLE or USB printer.
- BLE sends small pieces at a time, so a receipt takes a few seconds to come out. That's normal.
- A printer that went to sleep is reconnected when the next receipt is sent.

### USB

- The printer must appear as a plain USB device. Chrome then sends the receipt to its printer interface.
- **Android:** use a USB OTG adapter, and power the printer from its own power supply.
- **Windows:** see "Windows grabbed the USB printer" below. It's the most common USB problem.

### Serial (USB "COM port" printers and paired classic-Bluetooth printers)

- Pick the right **baud rate** in the panel, before or after connecting. The default is 9600.
  For paired Bluetooth printers the baud rate doesn't matter.
- Many printers that come with a "virtual COM port" driver (for example Epson's TM Virtual Port
  Driver, or the Windows driver that comes with many POS-58/POS-80 printers) appear here.

## Troubleshooting

**The panel says this browser can't talk to receipt printers.**
You're on an iPhone or iPad, in Firefox or Safari, or on a page that isn't https. Use Chrome or Edge
on a computer or Android device, or print through the print dialog.

**The Bluetooth printer isn't in the list.**
- Turn the printer off and on. Make sure it isn't connected to another phone, tablet or the vendor's
  app, because BLE printers accept only one connection at a time.
- Android 12 and newer: give Chrome the "Nearby devices" permission. Android 11 and older: turn on
  Location, which Android requires for Bluetooth scanning.
- Linux: Web Bluetooth may need to be switched on in `chrome://flags` ("Experimental Web Platform features").
- Still not listed: it's probably a classic-Bluetooth printer. See the Bluetooth section above.

**"This Bluetooth device has no printing service this app knows."**
The printer is BLE but uses a service the till doesn't know, or it's a classic printer that also
advertises BLE. Try **Connect Serial port** on a computer. If you can find the printer's BLE
service UUID (for example with the nRF Connect app), a developer can add it to `BLE_SERVICES` in
`static/escpos.js`.

**"The printer did not respond in time."**
The printer is off, out of range, asleep in a way it won't wake from, or busy with another device.
Turn it off and on, move it closer, and try again.

**Windows grabbed the USB printer ("Another driver or app is using this USB printer").**
When you plug in the printer, Windows installs its own printer driver, and that driver holds the device so
Chrome can't use it. Pick one of these:
1. **Use the serial route.** If the printer's driver package creates a COM port (a "virtual COM
   port" or "USB serial" driver), install that and use **Connect Serial port**.
2. **Replace the driver with WinUSB** using [Zadig](https://zadig.akeo.ie): choose the printer
   (Options → List All Devices), choose WinUSB, then press Replace Driver. Then **Connect USB** works.
   Windows printing to that printer (and the vendor's tools) stops working until you put the old
   driver back from Device Manager.
3. Keep the Windows driver and print through the print dialog.

Also close the vendor's utility or any other program that has the printer open.

**USB on Linux: access denied.**
Give your user access to the device with a udev rule, using the vendor and product IDs from `lsusb`:
`SUBSYSTEM=="usb", ATTR{idVendor}=="0416", ATTR{idProduct}=="5011", MODE="0666"` in
`/etc/udev/rules.d/60-receipt-printer.rules`, then replug. If the kernel's `usblp` module has claimed the
printer, unload it (`sudo rmmod usblp`) or blacklist it.

**Serial: nothing prints, or random characters print.**
The baud rate doesn't match the printer. Print the printer's self-test page (usually: hold FEED while
turning it on). It shows the baud rate. Set the same rate in the panel. 9600, 19200, 38400 and 115200
are the usual ones. On Windows, a paired Bluetooth printer creates two COM ports: use the **Outgoing** one.

**"The serial port could not be opened."**
Another tab, the vendor's tool or another program has the port open. Close them and try again.

**The text prints, but the QR code doesn't.**
The printer doesn't support QR codes. The e-invoice link is printed as text under where the QR code
would be.

**The drawer doesn't open.**
Check the cable is in the printer's DK port. Try **Open drawer** in the panel. If the printer works but
the drawer doesn't, the drawer may be wired to pin 5 or need 24 V (see Cash drawer).

**The till printed nothing after a sale and showed no error.**
Check that **Print the receipt after each sale** is ticked on this device. Settings are kept per
device and browser.

## For developers

- Module: `static/escpos.js`, no dependencies, exposes `window.SMPrint`:
  `supported()`, `settings()`, `saveSettings(partial)`, `connect(kind)` (from a click),
  `reconnect()`, `connected()`, `deviceName()`, `disconnect()`, `printReceipt(receipt, shop, lang)`,
  `openDrawer()`, `testPrint(shop, lang)`, `panel(lang, shop)`, `encodeReceipt(receipt, shop, opts)`.
  Each function that returns a promise rejects with an `Error` that has a translated `message` and a
  `code` (`NO_PRINTER`, `CANCELLED`, `TIMEOUT`, `UNSUPPORTED`, `USB_BUSY`, `SERIAL_BUSY`, `BLE_NO_SERVICE`, ...).
  Always `.catch()` them.
- `connected()` is true while a printer is selected on this page. A sleeping BLE printer still counts,
  because it is reconnected when the next job is sent.
- Jobs are queued, so a receipt and a drawer kick never interleave.
- Saved in `localStorage`: `sm.print.settings` and `sm.print.last` (the last device, for `reconnect()`).
- Tests: `node static/escpos.test.mjs` (exact bytes, receipt layout at 32 and 48 columns, transliteration,
  and fake Bluetooth, USB and serial devices).
