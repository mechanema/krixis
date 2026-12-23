# Changelog

## [0.6.0](https://github.com/mechanema/krixis/compare/krixis-v0.5.0...krixis-v0.6.0) (2026-12-23)


### 🚀 Features

* **decider:** add the Clef decider in shadow next to the fallback decider ([#96](https://github.com/mechanema/krixis/issues/96)) ([397f9a3](https://github.com/mechanema/krixis/commit/397f9a33683e0de6409cbffefb9c1ab0ca3f15e0)), closes [#95](https://github.com/mechanema/krixis/issues/95)
* **eval:** replay a reference set and report the factory metrics ([#97](https://github.com/mechanema/krixis/issues/97)) ([b904851](https://github.com/mechanema/krixis/commit/b904851c1c0c1a833e27e4c8f2e8b8d74313f5e1)), closes [#34](https://github.com/mechanema/krixis/issues/34)
* **orchestrator:** read the hard gate commands from a gate file ([#89](https://github.com/mechanema/krixis/issues/89)) ([a51f22b](https://github.com/mechanema/krixis/commit/a51f22b31fa05291d0bd356c870b56a4c4e33747)), closes [#88](https://github.com/mechanema/krixis/issues/88)
* **website:** rebuild the website as a Rust Worker ([#101](https://github.com/mechanema/krixis/issues/101)) ([ed175d9](https://github.com/mechanema/krixis/commit/ed175d90ffe7b5368b01b654475b5f46e97c7594))
* **worker:** set the sandbox instance type and document the deployment ([#93](https://github.com/mechanema/krixis/issues/93)) ([33f5b0f](https://github.com/mechanema/krixis/commit/33f5b0f2e0766ab27c8dfc57617936a9cc086f9a)), closes [#87](https://github.com/mechanema/krixis/issues/87)
* **worker:** wire the fallback decider through AI Gateway ([#90](https://github.com/mechanema/krixis/issues/90)) ([6f51847](https://github.com/mechanema/krixis/commit/6f518474d112e64944e652d93282a16e9e26d764)), closes [#86](https://github.com/mechanema/krixis/issues/86)


### 🐛 Bug Fixes

* **website:** build the website Worker on Workers Builds ([#102](https://github.com/mechanema/krixis/issues/102)) ([8026f17](https://github.com/mechanema/krixis/commit/8026f17feecb867ceee8f82ddf8ad0607a7b7473))


### 📚 Documentation

* **roadmap:** refresh the dependency table and the phase 2 issues ([#92](https://github.com/mechanema/krixis/issues/92)) ([4615bdd](https://github.com/mechanema/krixis/commit/4615bdd47a1fa455cda41397ef6c625e1acc6366)), closes [#25](https://github.com/mechanema/krixis/issues/25)

## [0.5.0](https://github.com/mechanema/krixis/compare/krixis-v0.4.0...krixis-v0.5.0) (2026-12-10)


### 🚀 Features

* add a hash-chained audit trail and a retention per data kind ([#77](https://github.com/mechanema/krixis/issues/77)) ([65ee707](https://github.com/mechanema/krixis/commit/65ee707c46c063c773de60d35622cfb5a40b59fe)), closes [#17](https://github.com/mechanema/krixis/issues/17)
* compile the rubrics, bound artifact bodies and budget the workers ([#79](https://github.com/mechanema/krixis/issues/79)) ([11a7c54](https://github.com/mechanema/krixis/commit/11a7c547563ecd7d4654f3dbe4bb040c49106aec)), closes [#21](https://github.com/mechanema/krixis/issues/21)
* index each run in D1 on every state change ([#75](https://github.com/mechanema/krixis/issues/75)) ([8168c2e](https://github.com/mechanema/krixis/commit/8168c2e645dc40c69799b3c103400c72d09cdaa5)), closes [#74](https://github.com/mechanema/krixis/issues/74)
* offload large tool outputs to R2 and read them back by range ([#78](https://github.com/mechanema/krixis/issues/78)) ([3308cb8](https://github.com/mechanema/krixis/commit/3308cb89aba2cdd4d3de8429b56260aac39e61b9)), closes [#22](https://github.com/mechanema/krixis/issues/22)
* **sandbox:** add a pinned Rust toolchain to the sandbox image ([#85](https://github.com/mechanema/krixis/issues/85)) ([eb439c7](https://github.com/mechanema/krixis/commit/eb439c79a132d6f17bd5d4b24c0f388ea8b7a46e)), closes [#82](https://github.com/mechanema/krixis/issues/82)
* **sandbox:** check the sandbox container under wrangler dev ([#80](https://github.com/mechanema/krixis/issues/80)) ([80cd6ab](https://github.com/mechanema/krixis/commit/80cd6ab0a0276972bab3f56f6f0e3b4db8dae5be)), closes [#52](https://github.com/mechanema/krixis/issues/52)
* **sandbox:** prefetch the crates of the lockfile ([#83](https://github.com/mechanema/krixis/issues/83)) ([05455fc](https://github.com/mechanema/krixis/commit/05455fce8b25c30c93fce073519f7f08d218b5cd)), closes [#51](https://github.com/mechanema/krixis/issues/51)


### 🐛 Bug Fixes

* **sandbox:** turn off the colors of the cargo that the crate test runs ([#84](https://github.com/mechanema/krixis/issues/84)) ([c008407](https://github.com/mechanema/krixis/commit/c0084078b4979c98998e1de7cf6830c94dc7e9c5))


### 📚 Documentation

* **spec:** compare the sandbox egress options ([#81](https://github.com/mechanema/krixis/issues/81)) ([489552a](https://github.com/mechanema/krixis/commit/489552a52a729fc855b0fb975efae49d962e5fff)), closes [#51](https://github.com/mechanema/krixis/issues/51)

## [0.4.0](https://github.com/mechanema/krixis/compare/krixis-v0.3.0...krixis-v0.4.0) (2026-12-08)


### 🚀 Features

* add a runtime kill switch, a stuck-run detector and an audit job ([#73](https://github.com/mechanema/krixis/issues/73)) ([9274929](https://github.com/mechanema/krixis/commit/927492904ba7310c0192dcf6e14d5c5e8c394085))
* **agent:** add the model side of the agent loop ([#59](https://github.com/mechanema/krixis/issues/59)) ([f871326](https://github.com/mechanema/krixis/commit/f87132699223d8b14cdbe900a0891c919f055a26)), closes [#33](https://github.com/mechanema/krixis/issues/33)
* **github:** check managed repositories and cap daily writes ([#70](https://github.com/mechanema/krixis/issues/70)) ([5316985](https://github.com/mechanema/krixis/commit/5316985ffeefdf4d4b336d26e575c3948f6110c2))
* **github:** mint per-write App tokens and route writes through a fork ([#67](https://github.com/mechanema/krixis/issues/67)) ([5a58421](https://github.com/mechanema/krixis/commit/5a58421e62a53412f401136fa4aa207261a1357a))
* **github:** seed the workspace and commit the patch through the API ([#72](https://github.com/mechanema/krixis/issues/72)) ([521c495](https://github.com/mechanema/krixis/commit/521c495d0f610d85a1b8462a2a9ffd63b06d7685))
* **ingress:** authorize triggers and start runs through a queue ([#71](https://github.com/mechanema/krixis/issues/71)) ([e6cd909](https://github.com/mechanema/krixis/commit/e6cd909b023132bb74d486bf8495beeefa358ea2)), closes [#20](https://github.com/mechanema/krixis/issues/20)
* **local:** run an intent locally from triage to the patch ([#69](https://github.com/mechanema/krixis/issues/69)) ([03c514b](https://github.com/mechanema/krixis/commit/03c514b9760102dd80f76bac7f9b0deb145f7ded)), closes [#23](https://github.com/mechanema/krixis/issues/23)
* **orchestrator:** drive the run state machine from the Durable Object ([#65](https://github.com/mechanema/krixis/issues/65)) ([fab58d9](https://github.com/mechanema/krixis/commit/fab58d9894b17459ffd6a546bc659a7b6ed12783))
* **policy:** add the argv command allowlist ([#63](https://github.com/mechanema/krixis/issues/63)) ([893a8e4](https://github.com/mechanema/krixis/commit/893a8e44726a8481a8034f7c4ebf3f29a1345f75)), closes [#12](https://github.com/mechanema/krixis/issues/12)
* **policy:** add the built-in forbidden paths and the glob matcher ([#62](https://github.com/mechanema/krixis/issues/62)) ([4fb1377](https://github.com/mechanema/krixis/commit/4fb137707f5590503e6b4ebefbed0ddb7fa5375d)), closes [#11](https://github.com/mechanema/krixis/issues/11)
* **policy:** add the final diff gate and its patch parser ([#64](https://github.com/mechanema/krixis/issues/64)) ([2a34cde](https://github.com/mechanema/krixis/commit/2a34cde3fe77c4cc23ae23292ee08d38669bffaf)), closes [#10](https://github.com/mechanema/krixis/issues/10)
* **policy:** implement the gate decision rules ([#61](https://github.com/mechanema/krixis/issues/61)) ([5fba3a2](https://github.com/mechanema/krixis/commit/5fba3a2c429d9d720b8abb7f17e6d777d9705718)), closes [#41](https://github.com/mechanema/krixis/issues/41)
* **sandbox:** run gitleaks as the secret scan hard gate ([#68](https://github.com/mechanema/krixis/issues/68)) ([8f389e0](https://github.com/mechanema/krixis/commit/8f389e0be2702937c891f9e7c667e502c281e3a4)), closes [#9](https://github.com/mechanema/krixis/issues/9)


### 🚨 Maintenance

* project name in settings ([354a6b4](https://github.com/mechanema/krixis/commit/354a6b43b291e04d2e80de3df155e0301534ba37))


### 📚 Documentation

* add architecture, deployment and run diagrams ([#66](https://github.com/mechanema/krixis/issues/66)) ([e4d7c56](https://github.com/mechanema/krixis/commit/e4d7c564eb7b30aae1ee0c36cccbb2fab81e7b6f))

## [0.3.0](https://github.com/mechanema/autourgos/compare/krixis-v0.2.0...krixis-v0.3.0) (2026-12-02)


### 🚀 Features

* **core:** implement the run state machine ([#48](https://github.com/mechanema/autourgos/issues/48)) ([acff41e](https://github.com/mechanema/autourgos/commit/acff41e69fc696bb7d0fc13b5e4413e7912b00a3)), closes [#40](https://github.com/mechanema/autourgos/issues/40)
* **decider:** add the Decider trait with mock and fallback deciders ([#47](https://github.com/mechanema/autourgos/issues/47)) ([0e0ad26](https://github.com/mechanema/autourgos/commit/0e0ad26c71c629de585b8b6e2d5a75e229f7a594)), closes [#8](https://github.com/mechanema/autourgos/issues/8)
* **sandbox:** drive a Cloudflare Container through the sandbox agent ([#49](https://github.com/mechanema/autourgos/issues/49)) ([5aeaa62](https://github.com/mechanema/autourgos/commit/5aeaa62eb10e16888058036bdda2181538f7931c)), closes [#6](https://github.com/mechanema/autourgos/issues/6)
* **website:** add the Krixis website and logo files ([#45](https://github.com/mechanema/autourgos/issues/45)) ([9d43964](https://github.com/mechanema/autourgos/commit/9d439647c6308f057cdf417383a4f9e29fd6adde))


### 🐛 Bug Fixes

* **core:** parse a patch hash with as_chunks ([#56](https://github.com/mechanema/autourgos/issues/56)) ([315d942](https://github.com/mechanema/autourgos/commit/315d942b6fb2be8c30a772d8fe9e7fa8862b1697))
* **workspace:** declare Rust 1.91, the minimum workers-rs 0.9.0 needs ([#54](https://github.com/mechanema/autourgos/issues/54)) ([67debf0](https://github.com/mechanema/autourgos/commit/67debf0e559511f8a5a3d48c4328c0d001966f56))


### 📚 Documentation

* record the agent loop decisions and refresh the roadmap ([#53](https://github.com/mechanema/autourgos/issues/53)) ([6451e65](https://github.com/mechanema/autourgos/commit/6451e65c06ae34a0182f582d5fe5b0889de8bf88))

## [0.2.0](https://github.com/mechanema/autourgos/compare/krixis-v0.1.0...krixis-v0.2.0) (2026-12-02)


### 🚀 Features

* **workspace:** split the binary crate into the autourgos-* crates ([#42](https://github.com/mechanema/autourgos/issues/42)) ([12fb606](https://github.com/mechanema/autourgos/commit/12fb6067d2fd1acf194dbd6d0b3b5b6f07413498)), closes [#39](https://github.com/mechanema/autourgos/issues/39)


### 🚨 Maintenance

* rename the project from Autourgos to Krixis ([#43](https://github.com/mechanema/autourgos/issues/43)) ([31b54dc](https://github.com/mechanema/autourgos/commit/31b54dc5ffe62b72bedb24f53116526efdbab202))


### 📚 Documentation

* add the Diátaxis documentation structure ([#37](https://github.com/mechanema/autourgos/issues/37)) ([8ffa974](https://github.com/mechanema/autourgos/commit/8ffa974c039e7c1e320fe6f1b0b8b053100055b3))
* **spec:** bootstrap the Autourgos specification ([#32](https://github.com/mechanema/autourgos/issues/32)) ([89c4a21](https://github.com/mechanema/autourgos/commit/89c4a21e2a46c2c333d7128034482fe80b7a0e8c))
* **spec:** define the gate decision rules ([#38](https://github.com/mechanema/autourgos/issues/38)) ([dd76b40](https://github.com/mechanema/autourgos/commit/dd76b40d1af7d7443704050bf9f0149f07ce9ee2)), closes [#18](https://github.com/mechanema/autourgos/issues/18)
* **spec:** write the run state machine ([#36](https://github.com/mechanema/autourgos/issues/36)) ([1276158](https://github.com/mechanema/autourgos/commit/12761588b54a227a443d482c2e83e0d9548fca8e)), closes [#19](https://github.com/mechanema/autourgos/issues/19)

## 0.1.0 (2026-12-02)


### 🚀 Features

* bootstrap autourgos as a rust binary ([a6bd22b](https://github.com/mechanema/autourgos/commit/a6bd22b49dad93c340e1bed011ecde3805f6885b))
* bootstrap autourgos as a rust binary ([077e533](https://github.com/mechanema/autourgos/commit/077e533cf18120733b2bbfa4371ed76b2f2bb479))


### 📚 Documentation

* **adr:** accept ADR-0002 and ADR-0003 ([#29](https://github.com/mechanema/autourgos/issues/29)) ([d5c3823](https://github.com/mechanema/autourgos/commit/d5c3823626364c239f9fa5cec13d9d5fcf86e0b2)), closes [#5](https://github.com/mechanema/autourgos/issues/5) [#13](https://github.com/mechanema/autourgos/issues/13)
* **adr:** host the orchestrator in a Rust Durable Object ([f92cc4b](https://github.com/mechanema/autourgos/commit/f92cc4b0b3f8d655c39deec7742552d9a458a797))
* **adr:** host the orchestrator in a Rust Durable Object ([e6d61a3](https://github.com/mechanema/autourgos/commit/e6d61a35849707570eaa2066f54d37a6d0bda239)), closes [#4](https://github.com/mechanema/autourgos/issues/4)
* **adr:** propose ingress authorization for run triggers ([4562d00](https://github.com/mechanema/autourgos/commit/4562d00093e2442d2d980c0a194908d9b0224a79))
* **adr:** propose ingress authorization for run triggers ([dad4b4b](https://github.com/mechanema/autourgos/commit/dad4b4b956b794f83aad4423a39674433a9604a5)), closes [#13](https://github.com/mechanema/autourgos/issues/13)
* **adr:** propose running the agent loop in the control plane ([d323f56](https://github.com/mechanema/autourgos/commit/d323f56a79adfcda1a6f585c3bc4a65576571016))
* **adr:** propose running the agent loop in the control plane ([752dfb6](https://github.com/mechanema/autourgos/commit/752dfb61b53a9e41e9dda75bd533a6f47b53a460)), closes [#5](https://github.com/mechanema/autourgos/issues/5)
* **roadmap:** add the roadmap and the MVP scope ([#30](https://github.com/mechanema/autourgos/issues/30)) ([102cc88](https://github.com/mechanema/autourgos/commit/102cc88e1421049eed21b7f1c03e1b72a7a33d8b)), closes [#24](https://github.com/mechanema/autourgos/issues/24)
