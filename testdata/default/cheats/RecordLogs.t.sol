// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity ^0.8.18;

import "utils/Test.sol";

contract Emitter {
    event LogAnonymous(bytes data) anonymous;

    event LogAnonymousTopic(bytes32 indexed topic, bytes data) anonymous;

    event LogTopic0(bytes data);

    event LogTopic1(uint256 indexed topic1, bytes data);

    event LogTopic12(uint256 indexed topic1, uint256 indexed topic2, bytes data);

    event LogTopic123(uint256 indexed topic1, uint256 indexed topic2, uint256 indexed topic3, bytes data);

    function emitAnonymousEvent(bytes memory data) public {
        emit LogAnonymous(data);
    }

    function emitAnonymousEvent(bytes32 topic, bytes memory data) public {
        emit LogAnonymousTopic(topic, data);
    }

    function emitEvent(bytes memory data) public {
        emit LogTopic0(data);
    }

    function emitEvent(uint256 topic1, bytes memory data) public {
        emit LogTopic1(topic1, data);
    }

    function emitEvent(uint256 topic1, uint256 topic2, bytes memory data) public {
        emit LogTopic12(topic1, topic2, data);
    }

    function emitEvent(uint256 topic1, uint256 topic2, uint256 topic3, bytes memory data) public {
        emit LogTopic123(topic1, topic2, topic3, data);
    }
}

contract Emitterv2 {
    Emitter emitter = new Emitter();

    function emitEvent(uint256 topic1, uint256 topic2, uint256 topic3, bytes memory data) public {
        emitter.emitEvent(topic1, topic2, topic3, data);
    }

    function getEmitterAddr() public view returns (address) {
        return address(emitter);
    }
}

contract RevertingEmitter is Test {
    event Emitted(uint256 value);

    uint256 stored;

    function emitValue(uint256 value) external {
        emit Emitted(value);
    }

    function emitAndRevert(uint256 value) external {
        emit Emitted(value);
        revert("reverted");
    }

    function emitAndHalt(uint256 value) external {
        emit Emitted(value);
        assembly {
            invalid()
        }
    }

    function emitAroundCaughtRevert(uint256 value) external {
        emit Emitted(value);
        try this.emitAndRevert(value + 1) {} catch {}
        emit Emitted(value + 2);
    }

    function drainEmitAndRevert(uint256 value) external {
        vm.getRecordedLogs();
        emit Emitted(value);
        revert("reverted");
    }

    function drainInChildEmitAndRevert(uint256 value) external {
        this.drain();
        emit Emitted(value);
        revert("reverted");
    }

    function drain() external {
        vm.getRecordedLogsJson();
    }

    function storeEmitAndRevert(uint256 value) external {
        emit Emitted(value);
        stored = value;
        revert("reverted");
    }

    function resetEmitAndRevert(uint256 value) external {
        vm.recordLogs();
        emit Emitted(value);
        revert("reverted");
    }
}

contract RevertingConstructorEmitter {
    event Emitted(uint256 value);

    constructor() {
        emit Emitted(1);
        revert("reverted");
    }
}

contract RecordLogsTest is Test {
    Emitter emitter;
    bytes32 internal seedTestData = keccak256(abi.encodePacked("Some data"));

    // Used on testRecordOnEmitDifferentDepths()
    event LogTopic(uint256 indexed topic1, bytes data);

    function setUp() public {
        emitter = new Emitter();
    }

    function generateTestData(uint8 n) internal returns (bytes memory) {
        bytes memory output = new bytes(n);

        for (uint8 i = 0; i < n; i++) {
            output[i] = seedTestData[i % 32];
            if (i % 32 == 31) {
                seedTestData = keccak256(abi.encodePacked(seedTestData));
            }
        }

        return output;
    }

    function testRecordOffGetsNothing() public {
        emitter.emitEvent(1, 2, 3, generateTestData(48));
        Vm.Log[] memory entries = vm.getRecordedLogs();

        assertEq(entries.length, 0);
    }

    function testRecordOnNoLogs() public {
        vm.recordLogs();
        Vm.Log[] memory entries = vm.getRecordedLogs();

        assertEq(entries.length, 0);
    }

    function testRecordOnSingleLog() public {
        bytes memory testData = "Event Data in String";

        vm.recordLogs();
        emitter.emitEvent(1, 2, 3, testData);
        Vm.Log[] memory entries = vm.getRecordedLogs();

        assertEq(entries.length, 1);
        assertEq(entries[0].topics.length, 4);
        assertEq(entries[0].topics[0], keccak256("LogTopic123(uint256,uint256,uint256,bytes)"));
        assertEq(entries[0].topics[1], bytes32(uint256(1)));
        assertEq(entries[0].topics[2], bytes32(uint256(2)));
        assertEq(entries[0].topics[3], bytes32(uint256(3)));
        assertEq(abi.decode(entries[0].data, (string)), string(testData));
        assertEq(entries[0].emitter, address(emitter));
    }

    // TODO
    // This crashes on decoding!
    //   The application panicked (crashed).
    //   Message:  index out of bounds: the len is 0 but the index is 0
    //   Location: <local-dir>/evm/src/trace/decoder.rs:299
    function NOtestRecordOnAnonymousEvent() public {
        bytes memory testData = generateTestData(48);

        vm.recordLogs();
        emitter.emitAnonymousEvent(testData);
        Vm.Log[] memory entries = vm.getRecordedLogs();

        assertEq(entries.length, 1);
    }

    function testRecordOnSingleLogTopic0() public {
        bytes memory testData = generateTestData(48);

        vm.recordLogs();
        emitter.emitEvent(testData);
        Vm.Log[] memory entries = vm.getRecordedLogs();

        assertEq(entries.length, 1);
        assertEq(entries[0].topics.length, 1);
        assertEq(entries[0].topics[0], keccak256("LogTopic0(bytes)"));
        // While not a proper string, this conversion allows the comparison.
        assertEq(abi.decode(entries[0].data, (string)), string(testData));
        assertEq(entries[0].emitter, address(emitter));
    }

    function testEmitRecordEmit() public {
        bytes memory testData0 = generateTestData(32);
        emitter.emitEvent(1, 2, testData0);

        vm.recordLogs();
        bytes memory testData1 = generateTestData(16);
        emitter.emitEvent(3, testData1);
        Vm.Log[] memory entries = vm.getRecordedLogs();

        assertEq(entries.length, 1);
        assertEq(entries[0].topics.length, 2);
        assertEq(entries[0].topics[0], keccak256("LogTopic1(uint256,bytes)"));
        assertEq(entries[0].topics[1], bytes32(uint256(3)));
        assertEq(abi.decode(entries[0].data, (string)), string(testData1));
        assertEq(entries[0].emitter, address(emitter));
    }

    function testRecordOnEmitDifferentDepths() public {
        vm.recordLogs();

        bytes memory testData0 = generateTestData(16);
        emit LogTopic(1, testData0);

        bytes memory testData1 = generateTestData(20);
        emitter.emitEvent(2, 3, testData1);

        bytes memory testData2 = generateTestData(24);
        Emitterv2 emitter2 = new Emitterv2();
        emitter2.emitEvent(4, 5, 6, testData2);

        Vm.Log[] memory entries = vm.getRecordedLogs();

        assertEq(entries.length, 3);

        assertEq(entries[0].topics.length, 2);
        assertEq(entries[0].topics[0], keccak256("LogTopic(uint256,bytes)"));
        assertEq(entries[0].topics[1], bytes32(uint256(1)));
        assertEq(abi.decode(entries[0].data, (string)), string(testData0));
        assertEq(entries[0].emitter, address(this));

        assertEq(entries[1].topics.length, 3);
        assertEq(entries[1].topics[0], keccak256("LogTopic12(uint256,uint256,bytes)"));
        assertEq(entries[1].topics[1], bytes32(uint256(2)));
        assertEq(entries[1].topics[2], bytes32(uint256(3)));
        assertEq(abi.decode(entries[1].data, (string)), string(testData1));
        assertEq(entries[1].emitter, address(emitter));

        assertEq(entries[2].topics.length, 4);
        assertEq(entries[2].topics[0], keccak256("LogTopic123(uint256,uint256,uint256,bytes)"));
        assertEq(entries[2].topics[1], bytes32(uint256(4)));
        assertEq(entries[2].topics[2], bytes32(uint256(5)));
        assertEq(entries[2].topics[3], bytes32(uint256(6)));
        assertEq(abi.decode(entries[2].data, (string)), string(testData2));
        assertEq(entries[2].emitter, emitter2.getEmitterAddr());
    }

    function testRecordedLogsJson() public {
        bytes memory testData = "Event Data in String";

        vm.recordLogs();
        emitter.emitEvent(1, 2, 3, testData);
        string memory logsJson = vm.getRecordedLogsJson();

        // Verify JSON structure and values
        assertGt(bytes(logsJson).length, 0);

        // Verify emitter address
        string memory emitterAddr = vm.parseJsonString(logsJson, "[0].emitter");
        assertEq(vm.parseAddress(emitterAddr), address(emitter));

        // Verify topics - first topic is event signature
        string[] memory topics = vm.parseJsonStringArray(logsJson, "[0].topics");
        assertEq(topics.length, 4);
        assertEq(vm.parseBytes32(topics[0]), keccak256("LogTopic123(uint256,uint256,uint256,bytes)"));
        assertEq(vm.parseBytes32(topics[1]), bytes32(uint256(1)));
        assertEq(vm.parseBytes32(topics[2]), bytes32(uint256(2)));
        assertEq(vm.parseBytes32(topics[3]), bytes32(uint256(3)));

        // Verify data is hex-encoded
        string memory data = vm.parseJsonString(logsJson, "[0].data");
        assertGt(bytes(data).length, 2); // At least "0x"
    }

    function testRecordedLogsJsonEmpty() public {
        vm.recordLogs();
        string memory logsJson = vm.getRecordedLogsJson();

        // Empty array
        assertEq(logsJson, "[]");
    }

    function testRecordsConsumednAsRead() public {
        Vm.Log[] memory entries;

        emitter.emitEvent(1, generateTestData(16));

        // hit record now
        vm.recordLogs();

        entries = vm.getRecordedLogs();
        assertEq(entries.length, 0);

        // emit after calling .getRecordedLogs()
        emitter.emitEvent(2, 3, generateTestData(24));

        entries = vm.getRecordedLogs();
        assertEq(entries.length, 1);
        assertEq(entries[0].topics.length, 3);
        assertEq(entries[0].emitter, address(emitter));

        // let's emit two more!
        emitter.emitEvent(4, 5, 6, generateTestData(20));
        emitter.emitEvent(generateTestData(32));

        entries = vm.getRecordedLogs();
        assertEq(entries.length, 2);
        assertEq(entries[0].topics.length, 4);
        assertEq(entries[1].topics.length, 1);
        assertEq(entries[0].emitter, address(emitter));
        assertEq(entries[1].emitter, address(emitter));

        // the last one
        emitter.emitEvent(7, 8, 9, generateTestData(24));

        entries = vm.getRecordedLogs();
        assertEq(entries.length, 1);
        assertEq(entries[0].topics.length, 4);
        assertEq(entries[0].emitter, address(emitter));
    }

    function testRecordLogsDiscardsRevertedCallLogs() public {
        RevertingEmitter reverting = new RevertingEmitter();
        vm.recordLogs();

        reverting.emitAroundCaughtRevert(1);
        try reverting.emitAndHalt(4) {} catch {}
        vm.expectRevert("reverted");
        reverting.emitAndRevert(5);
        try new RevertingConstructorEmitter() {} catch {}

        Vm.Log[] memory entries = vm.getRecordedLogs();
        assertEq(entries.length, 2);
        assertEq(entries[0].emitter, address(reverting));
        assertEq(entries[0].topics[0], keccak256("Emitted(uint256)"));
        assertEq(abi.decode(entries[0].data, (uint256)), 1);
        assertEq(entries[1].emitter, address(reverting));
        assertEq(abi.decode(entries[1].data, (uint256)), 3);
    }

    function testRecordLogsDiscardsRevertedCallLogsAfterDrain() public {
        RevertingEmitter reverting = new RevertingEmitter();
        vm.recordLogs();

        reverting.emitValue(1);
        try reverting.drainEmitAndRevert(2) {} catch {}
        assertEq(vm.getRecordedLogs().length, 0);

        reverting.emitValue(3);
        try reverting.drainInChildEmitAndRevert(4) {} catch {}
        assertEq(vm.getRecordedLogs().length, 0);

        reverting.emitValue(5);
        try reverting.resetEmitAndRevert(6) {} catch {}
        assertEq(vm.getRecordedLogs().length, 0);

        reverting.emitValue(7);
        Vm.Log[] memory entries = vm.getRecordedLogs();
        assertEq(entries.length, 1);
        assertEq(abi.decode(entries[0].data, (uint256)), 7);
    }

    function onStoreRecordLogs(address, bytes32, bytes32, bytes32) external {
        require(msg.sender == address(vm), "only storage hook");
        vm.recordLogs();
    }

    function testRecordLogsDiscardsRevertedCallLogsAfterStorageHook() public {
        RevertingEmitter reverting = new RevertingEmitter();
        vm.registerSstoreHook(address(reverting), this.onStoreRecordLogs.selector);
        vm.recordLogs();

        reverting.emitValue(1);
        try reverting.storeEmitAndRevert(2) {} catch {}

        Vm.Log[] memory entries = vm.getRecordedLogs();
        assertEq(entries.length, 1);
        assertEq(abi.decode(entries[0].data, (uint256)), 1);
    }

    bytes32 constant TOPIC0 = keccak256("LogTopic0(bytes)");
    bytes32 constant TOPIC1 = keccak256("LogTopic1(uint256,bytes)");
    bytes32 constant TOPIC12 = keccak256("LogTopic12(uint256,uint256,bytes)");

    function anyEmitter() internal pure returns (address[] memory) {
        return new address[](0);
    }

    function anySelector() internal pure returns (bytes32[] memory) {
        return new bytes32[](0);
    }

    function only(address a) internal pure returns (address[] memory emitters) {
        emitters = new address[](1);
        emitters[0] = a;
    }

    function only(bytes32 a) internal pure returns (bytes32[] memory selectors) {
        selectors = new bytes32[](1);
        selectors[0] = a;
    }

    function either(address a, address b) internal pure returns (address[] memory emitters) {
        emitters = new address[](2);
        (emitters[0], emitters[1]) = (a, b);
    }

    function either(bytes32 a, bytes32 b) internal pure returns (bytes32[] memory selectors) {
        selectors = new bytes32[](2);
        (selectors[0], selectors[1]) = (a, b);
    }

    /// Emits `LogTopic0`, `LogTopic1` and `LogTopic12` from `target`.
    function emitAll(Emitter target) internal {
        target.emitEvent("");
        target.emitEvent(1, "");
        target.emitEvent(1, 2, "");
    }

    function assertLog(Vm.Log memory log, Emitter target, bytes32 selector) internal {
        assertEq(log.emitter, address(target));
        assertEq(log.topics[0], selector);
    }

    function testRecordLogsFilterEmitters() public {
        Emitter other = new Emitter();
        Emitter ignored = new Emitter();

        vm.recordLogs(only(address(other)), anySelector());
        emitter.emitEvent("");
        other.emitEvent(1, "");
        Vm.Log[] memory entries = vm.getRecordedLogs();
        assertEq(entries.length, 1);
        assertLog(entries[0], other, TOPIC1);

        vm.recordLogs(either(address(emitter), address(other)), anySelector());
        emitter.emitEvent("");
        ignored.emitEvent("");
        other.emitEvent(1, "");
        entries = vm.getRecordedLogs();
        assertEq(entries.length, 2);
        assertLog(entries[0], emitter, TOPIC0);
        assertLog(entries[1], other, TOPIC1);
    }

    function testRecordLogsFilterSelectors() public {
        Emitter other = new Emitter();

        vm.recordLogs(anyEmitter(), only(TOPIC1));
        emitAll(emitter);
        emitAll(other);
        Vm.Log[] memory entries = vm.getRecordedLogs();
        assertEq(entries.length, 2);
        assertLog(entries[0], emitter, TOPIC1);
        assertLog(entries[1], other, TOPIC1);

        vm.recordLogs(anyEmitter(), either(TOPIC12, TOPIC0));
        emitAll(emitter);
        entries = vm.getRecordedLogs();
        assertEq(entries.length, 2);
        assertLog(entries[0], emitter, TOPIC0);
        assertLog(entries[1], emitter, TOPIC12);
    }

    // Only the first topic is compared with the selectors.
    function testRecordLogsFilterIgnoresOtherTopics() public {
        vm.recordLogs(anyEmitter(), only(bytes32(uint256(1))));
        emitAll(emitter);
        assertEq(vm.getRecordedLogs().length, 0);
    }

    // A log has to match both arrays.
    function testRecordLogsFilterEmittersAndSelectors() public {
        Emitter other = new Emitter();

        vm.recordLogs(only(address(other)), only(TOPIC12));
        emitAll(emitter);
        emitAll(other);
        Vm.Log[] memory entries = vm.getRecordedLogs();
        assertEq(entries.length, 1);
        assertLog(entries[0], other, TOPIC12);
    }

    function testRecordLogsFilterEmptyRecordsAll() public {
        vm.recordLogs(anyEmitter(), anySelector());
        emitAll(emitter);
        emitter.emitAnonymousEvent("");
        assertEq(vm.getRecordedLogs().length, 4);
    }

    function testRecordLogsFilterJson() public {
        vm.recordLogs(anyEmitter(), only(TOPIC1));
        emitAll(emitter);
        string memory logsJson = vm.getRecordedLogsJson();
        assertEq(vm.parseBytes32(vm.parseJsonStringArray(logsJson, "[0].topics")[0]), TOPIC1);
        assertTrue(!vm.keyExistsJson(logsJson, "[1]"));
    }

    function testRecordLogsFilterStaysAfterRead() public {
        vm.recordLogs(anyEmitter(), only(TOPIC1));
        emitAll(emitter);
        assertEq(vm.getRecordedLogs().length, 1);
        emitAll(emitter);
        vm.getRecordedLogsJson();
        emitAll(emitter);
        assertEq(vm.getRecordedLogs().length, 1);
    }

    function testRecordLogsReplacesFilter() public {
        vm.recordLogs(only(address(emitter)), only(TOPIC1));
        emitAll(emitter);

        // Drops the log recorded above and the emitter filter.
        Emitter other = new Emitter();
        vm.recordLogs(anyEmitter(), only(TOPIC0));
        emitAll(other);
        Vm.Log[] memory entries = vm.getRecordedLogs();
        assertEq(entries.length, 1);
        assertLog(entries[0], other, TOPIC0);

        vm.recordLogs();
        emitAll(emitter);
        assertEq(vm.getRecordedLogs().length, 3);
    }

    // The first topic of an anonymous event is its first indexed argument, so an event that is not
    // `LogTopic1` is recorded as one here. The two cannot be told apart from the log.
    function testRecordLogsFilterAnonymousEvent() public {
        vm.recordLogs(anyEmitter(), only(TOPIC1));
        emitter.emitAnonymousEvent(TOPIC1, "matches");
        emitter.emitAnonymousEvent(TOPIC0, "other argument");
        emitter.emitAnonymousEvent("no topics");

        Vm.Log[] memory entries = vm.getRecordedLogs();
        assertEq(entries.length, 1);
        assertEq(entries[0].topics.length, 1);
        assertLog(entries[0], emitter, TOPIC1);
        assertEq(abi.decode(entries[0].data, (string)), "matches");
    }

    function testRecordLogsFilterDiscardsRevertedCallLogs() public {
        RevertingEmitter reverting = new RevertingEmitter();
        vm.recordLogs(only(address(reverting)), only(keccak256("Emitted(uint256)")));

        reverting.emitValue(1);
        emitAll(emitter);
        reverting.emitAroundCaughtRevert(2);
        try reverting.emitAndRevert(5) {} catch {}
        emitAll(emitter);

        Vm.Log[] memory entries = vm.getRecordedLogs();
        assertEq(entries.length, 3);
        assertEq(abi.decode(entries[0].data, (uint256)), 1);
        assertEq(abi.decode(entries[1].data, (uint256)), 2);
        assertEq(abi.decode(entries[2].data, (uint256)), 4);
    }

    // The callback's unfiltered `recordLogs` leaves the filter of the interrupted frame alone.
    function testRecordLogsFilterStaysAfterStorageHook() public {
        RevertingEmitter reverting = new RevertingEmitter();
        vm.registerSstoreHook(address(reverting), this.onStoreRecordLogs.selector);
        vm.recordLogs(only(address(emitter)), anySelector());

        try reverting.storeEmitAndRevert(1) {} catch {}
        reverting.emitValue(2);
        emitter.emitEvent("");

        Vm.Log[] memory entries = vm.getRecordedLogs();
        assertEq(entries.length, 1);
        assertLog(entries[0], emitter, TOPIC0);
    }

    // Never calls `recordLogs`, so a filter of the interrupted frame would show here.
    function onStoreReadLogs(address, bytes32, bytes32, bytes32) external {
        require(msg.sender == address(vm), "only storage hook");
        vm.getRecordedLogs();
        emitter.emitEvent("");
        hookLogs = vm.getRecordedLogs().length;
    }

    uint256 hookLogs;
    uint256 hookedSlot;

    function testRecordLogsFilterSkipsStorageHook() public {
        vm.registerSstoreHook(address(this), this.onStoreReadLogs.selector);
        vm.recordLogs(only(address(this)), anySelector());

        hookedSlot = 1;
        assertEq(hookLogs, 1);
    }

    event LogTopic1(uint256 indexed topic1, bytes data);

    // `expectEmit` also sees the logs that the filter leaves out.
    function testRecordLogsFilterKeepsExpectEmit() public {
        vm.recordLogs(anyEmitter(), only(TOPIC0));
        vm.expectEmit(address(emitter));
        emit LogTopic1(1, "");
        emitter.emitEvent(1, "");
        assertEq(vm.getRecordedLogs().length, 0);
    }
}
