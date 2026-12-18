# [1.11.0](https://github.com/harbrdata/mac-toolbar-claude-meter/compare/1.10.4...1.11.0) (2026-12-18)


### Bug Fixes

* address review findings on multi-account support ([6850f87](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/6850f87d7337c4f769829f290d510c019f92dcce))
* clear the old token expiry when a new token's lifetime is unknown ([94ecfae](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/94ecfaeb02a8c36d64970af44deaeb26895d06c7))
* read the Keychain off the main thread and tidy account edge cases ([ecdb82f](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/ecdb82fdc1320df834ea9a03061c40edb243981c))


### Features

* add Fable dial and alert, and support multiple Claude accounts ([978b033](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/978b033fb74544ba349017bf52b25b7600f6cc21))

## [1.10.4](https://github.com/harbrdata/mac-toolbar-claude-meter/compare/1.10.3...1.10.4) (2026-09-18)


### Bug Fixes

* **about:** Add copyright ([374cfd9](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/374cfd9d02c868ed5bd82868a558ea2e4149c244))
* **about:** Show copyright in dropdown menu ([646e7d2](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/646e7d2a98e45e1d8bf83b49ab592c11b92dbf2e))

## [1.10.3](https://github.com/harbrdata/mac-toolbar-claude-meter/compare/1.10.2...1.10.3) (2026-09-18)


### Bug Fixes

* **build:** Add an admin prompt ([051f3c7](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/051f3c7e1f7a5ffee548468a437e432bd696409e))
* **build:** run quarantine strip and codesign as root, don't abort on osacompile failure ([f6de22e](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/f6de22e5e5463d770999dd11deb9b0203e881479))
* **build:** use array to safely quote helper app binary path ([c096a68](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/c096a68aa9d6f67515b021a3dcd11eb50e587fcb))
* **usage:** fix file icon ([30e4c97](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/30e4c97b3d00bd24b32143f396b6fcdca2f27c52))

## [1.10.2](https://github.com/harbrdata/mac-toolbar-claude-meter/compare/1.10.1...1.10.2) (2026-09-18)


### Bug Fixes

* **credits:** Add credits usage info ([79a40ac](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/79a40acbc61e40dcb086b65a3d2f9d160e60060e))
* **credits:** Hide dial and reset alert flag when credits are disabled ([5181c02](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/5181c02ac2eb6e53e45c1d8d4ae6ff71a9e5443c))
* **credits:** Round fractional minor units and index selectors by zip ([5c9b738](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/5c9b738c15bc802f833d3dd4a03f300315cf8bf3))

## [1.10.1](https://github.com/harbrdata/mac-toolbar-claude-meter/compare/1.10.0...1.10.1) (2026-08-13)


### Bug Fixes

* **dmg:** bake the Finder layout so CI ships a styled DMG ([9372050](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/93720505e88fb82a457e1015069732b16b3d1523))
* **dmg:** centre the icon pair evenly across the window ([89fc47c](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/89fc47c231cf6e59747606027e746c12a3bd9b7c))
* **dmg:** fail fast when the mountpoint can't be determined ([be33063](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/be3306377c87e205729502c207e06dcd11f5680c))
* **dmg:** fit the hidden items inside the icon view ([617da92](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/617da92a0f883b377e8422ba45471986e071a31a))
* **dmg:** keep the caption and Install label clear of the scrollbars ([5295917](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/529591722892c3adb71e8e07c69a5acbcb8e9828))
* **dmg:** keep the hidden items inside the DMG window ([23dc772](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/23dc7721e12c1c8d06dd53b752b3d81a47a2eba7))
* **dmg:** park the hidden items below the visible area ([0abfd36](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/0abfd36894ac36928d5ae67be1073a0b6f45788a))
* **dmg:** restore the background image and guard against losing it ([9a3567a](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/9a3567a84dae4aeac3fb76a6221c9fc69b4fb635))

# [1.10.0](https://github.com/harbrdata/mac-toolbar-claude-meter/compare/1.9.0...1.10.0) (2026-08-13)


### Bug Fixes

* **ci:** attach the DMG to GitHub releases ([0a4e58d](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/0a4e58dd87cfe5700f8f0bd697b2ae6337d938f5))
* **ci:** use a full clone for checkout ([7544316](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/7544316120a6569055ccd17942a036fb7d868e07))


### Features

* show app version in the menu ([275be2b](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/275be2bdfe72d2caab5693d5927a3eeee17504f0))

# [1.9.0](https://github.com/harbrdata/mac-toolbar-claude-meter/compare/1.8.0...1.9.0) (2026-08-12)


### Bug Fixes

* **auth:** Check cached token fingerprint ([95ca709](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/95ca70963f82abad6e4ad347ad1f0748e633b7f0))
* **ci:** use HTTPS remote for semantic-release push ([46e6be2](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/46e6be2c467c34141190f74bb73ace931fbfeba7))


### Features

* add 7d window alert and dual-window toolbar display ([521a89a](https://github.com/harbrdata/mac-toolbar-claude-meter/commit/521a89a1898ca7e21c0818e73fe1af1c6f780e5a))
