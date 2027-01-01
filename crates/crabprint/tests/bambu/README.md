Certificates for the stand-in of a Bambu Lab printer in `../bambu.rs`. They are made up, and nothing trusts them but those
tests, so the key here is no secret.

- `ca`: takes the place of Bambu Lab
- `printer`: signed by `ca`, in X.509's first version like those of older printers, with `printer.key`
- `other.key`: for somebody who copied the printer's certificate, but does not have its key
- `model`, `newer`: one signed by `ca` for a model, and a printer's that is signed by that
- `forged`: signed with a printer's key, which may not sign others
- `stranger`: signed by itself
- `old`: signed by `ca`, and out of date
