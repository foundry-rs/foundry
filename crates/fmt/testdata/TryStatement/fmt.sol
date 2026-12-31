interface Unknown {
    function empty() external;
    function lookup() external returns (uint256);
    function lookupMultipleValues()
        external
        returns (uint256, uint256, uint256, uint256, uint256);

    function doSomething() external;
    function doSomethingElse() external;

    function handleError() external;
}

contract TryStatement {
    Unknown unknown;

    function test() external {
        try unknown.empty() {} catch {}

        try unknown.lookup() returns (uint256) {} catch Error(string memory) {}

        try unknown.lookup() returns (uint256) {}
            catch Error(string memory) {}
            catch (bytes memory) {}

        try unknown.lookup() returns (uint256) {} catch (bytes memory) {}

        try unknown.empty() {
            unknown.doSomething();
        } catch {
            unknown.handleError();
        }

        try unknown.empty() {
            unknown.doSomething();
        }
            catch Error(string memory) {}
            catch Panic(uint256) {}
        catch {
            unknown.handleError();
        }

        try unknown.lookupMultipleValues() returns (
            uint256, uint256, uint256, uint256, uint256
        ) {}
            catch Error(string memory) {}
            catch {}

        try unknown.lookupMultipleValues() returns (
            uint256, uint256, uint256, uint256, uint256
        ) {
            unknown.doSomething();
        } catch Error(string memory) {
            unknown.handleError();
        } catch {}

        // comment1
        try /* comment2 */ unknown.lookup() // comment3
        returns (
            uint256 // comment4
        ) {} // comment5
            catch { /* comment6 */ }

        // comment7
        try unknown.empty() { // comment8
            unknown.doSomething();
        } /* comment9 */ catch /* comment10 */ Error(string memory) {
            unknown.handleError();
        } catch /* comment11 */ Panic(uint256) {
            unknown.handleError();
        } catch {}
    }

    function test_multiParam() {
        Mock mock = new Mock();

        try mock.add(2, 3) {
            revert();
        } catch (bytes memory err) {
            require(keccak256(err) == keccak256(ERROR_MESSAGE));
        }
    }

    function test_multiComment() {
        try vm.envString("API_KEY") returns (string memory) {
            console2.log("Forked Ethereum mainnet");
            // Fork mainnet at a specific block for consistency
            vm.createSelectFork(vm.rpcUrl("mainnet"), 21_900_000);
            // do something
        } catch {
            /* sadness */
            // more sadness
            revert();
        }
    }

    function try_reallyLongCall() {
        try AggregatorV3Interface(oracle).latestRoundData() returns (
            uint80, int256 _price, uint256, uint256 _updatedAt, uint80
        ) {
            return true;
        } catch {} // https://github.com/foundry-rs/foundry/issues/12240
    }

    function test_commentsInEmptyBlocks() {
        try unknown.empty() {
            // isolated
        } catch {
            // isolated
        }
        try unknown.empty() { // trailing
        } catch { // trailing
            // isolated
        }
        try unknown.empty() {
            // before the block
        } catch {
            // before the block
        }
        try unknown.empty() {
            // before the block
        } catch {
            unknown.handleError();
        }
        try unknown.lookup() returns (
            uint256
            // behind the parameter
        ) {}
        catch Error(string memory) {
            // before the block
        }
        try unknown.empty() {
            // isolated
        } catch {}
        try unknown.empty() {}
        catch {
            // isolated
        }
        try unknown.empty() { /* mixed */ } catch { /* mixed */ }
    }

    function test_commentsBetweenClauses() {
        try AggregatorV3Interface(oracle).latestRoundData() {}
            // solhint-disable-next-line no-empty-blocks
            catch {}
        try unknown.empty() {} // trailing
            // isolated
            catch Error(string memory) {}
            // isolated
            catch Panic(uint256) {} // trailing
            catch {}
        try unknown.empty() {
            unknown.doSomething();
        } // trailing
        catch Error(string memory) {
            unknown.handleError();
        }
        // isolated
        catch Panic(uint256) {
            unknown.handleError();
        } /* mixed */ // trailing
        catch {
            unknown.handleError();
        } // last
        try unknown.empty() {
            unknown.doSomething();
        }
            // isolated
            catch {}
    }
}
