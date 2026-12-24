// SPDX-License-Identifier: MIT

package naxriscv.lsu

import naxriscv.Fetch
import spinal.core._
import spinal.lib._

object RptPrefetcher {
  private val SetBits = 6
  private val TagBits = 12
  val PcBits = SetBits + TagBits

  def pcKey(pc: UInt): UInt = pc(Fetch.SLICE_RANGE_LOW, PcBits bits)

  case class Access() extends Bundle {
    val pc = UInt(PcBits bits)
    val address = UInt(32 bits)
    val store = Bool()
  }

  case class Command() extends Bundle {
    val address = UInt(32 bits)
    val unique = Bool()
  }
}

// A VexiiRiscv-style reference prediction table, with next-line fallback
// and one block of lookahead to bound refill and interconnect traffic.
class RptPrefetcher(lineBytes: Int, cacheable: UInt => Bool) extends Component {
  import RptPrefetcher._

  val io = new Bundle {
    val access = slave Flow(Access())
    val cmd = master Stream(Command())
  }

  val offsetBits = log2Up(lineBytes)
  val pageLineBits = 12 - offsetBits
  val lineBits = 32 - offsetBits
  val sets = 1 << SetBits
  case class Entry() extends Bundle {
    val tag = Bits((TagBits + 1) bits)
    val line = UInt(lineBits bits)
    val stride = SInt((pageLineBits + 1) bits)
    val score = UInt(2 bits)
  }

  // Infer a simple dual-port block RAM. Reset only the valid bits.
  val table = Mem(Bits(Entry().getBitsWidth bits), sets)
  table.addAttribute("ram_style", "block")
  val valid = Reg(Bits(sets bits)) init(0)
  val index = io.access.pc(SetBits - 1 downto 0) ^ io.access.store.asUInt.resize(SetBits)
  val readIndex = RegNext(index)
  val evalIndex = RegNext(readIndex)
  val readValid, evalValid = RegInit(False)
  // Sample another set every cycle. Drop same-set samples until the update
  // retires, so no RAM read ever needs a read-during-write bypass.
  val accept = io.access.valid && cacheable(io.access.address) &&
    !(readValid && index === readIndex) && !(evalValid && index === evalIndex)
  readValid := accept
  evalValid := readValid
  val previous = Entry()
  previous.assignFromBits(table.readSync(index, accept))
  val access = RegNext(io.access.payload)
  val line = access.address(31 downto offsetBits)
  val tag = access.store ## access.pc.dropLow(SetBits)
  val sameStream = valid(readIndex) && previous.tag === tag &&
    previous.line.dropLow(pageLineBits) === line.dropLow(pageLineBits)
  val delta = (line.resize(pageLineBits) -^ previous.line.resize(pageLineBits)).asSInt

  val matched = RegNext(sameStream)
  val step = RegNext(delta)
  val old = RegNext(previous)
  val next = Entry()
  next.tag := RegNext(tag)
  next.line := RegNext(line)
  val moved = step =/= 0
  val sameStride = step === old.stride
  next.stride := old.stride
  next.score := old.score
  when(!matched) {
    next.stride := 0
    next.score := 0
  } elsewhen(moved) {
    next.stride := step
    next.score := sameStride.mux(old.score +| U(1, 2 bits), U(1, 2 bits))
  }
  table.write(evalIndex, next.asBits, evalValid)
  when(evalValid) {
    valid(evalIndex) := True
  }

  val predictStride = matched && sameStride && old.score.msb
  val advance = predictStride.mux(step, S(1, step.getWidth bits))
  val targetLine = RegNext((next.line.asSInt + advance.resize(lineBits)).asUInt)
  val basePage = RegNext(next.line.dropLow(pageLineBits).asUInt)
  val targetAddress = targetLine @@ U(0, offsetBits bits)
  val predictionValid = RegNext(evalValid && (!matched || moved)) init(False)
  val queue = new StreamFifo(Command(), 4, withAsyncRead = true, useVec = true)
  queue.io.push.valid := queue.io.push.ready && predictionValid && targetAddress(31 downto 12) === basePage &&
    cacheable(targetAddress)
  queue.io.push.address := targetAddress
  queue.io.push.unique := RegNext(next.tag.msb)
  // A full queue drops predictions. It never applies backpressure to retirement.
  io.cmd << queue.io.pop.stage()
}
