// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity 0.8.33;

interface Vm {
    function prank(address) external;
    function assume(bool) external pure;
    function etch(address, bytes calldata) external;
    function deal(address, uint256) external;
    function warp(uint256) external;
    function assertTrue(bool) external pure;
    function readFile(string calldata) external view returns (string memory);
    function parseBytes(string calldata) external pure returns (bytes memory);
}

/// Symbolic values, made by halmos.
interface Svm {
    function createUint256(string calldata) external returns (uint256);
    function createUint(uint256, string calldata) external returns (uint256);
    function createAddress(string calldata) external returns (address);
    function createBool(string calldata) external returns (bool);
    function createBytes(uint256, string calldata) external returns (bytes memory);
}

interface IRouter {
    function swap(address, uint256, address, uint256, address, uint256, bytes calldata)
        external
        payable
        returns (uint256);
    function attempt(address, uint256, bytes calldata) external;
    function unlockCallback(bytes calldata) external returns (bytes memory);
    function uniswapV3SwapCallback(int256, int256, bytes calldata) external;
    function pancakeV3SwapCallback(int256, int256, bytes calldata) external;
}

Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);
Svm constant svm = Svm(0xF3993A62377BCd56AE39D773740A5390411E8BC9);
address payable constant ROUTER = payable(0x00000000000000000000000000000000C0DE0001);
address constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
address constant V4 = 0x000000000004444c5dc75cB358380D2e3dE08A90;
