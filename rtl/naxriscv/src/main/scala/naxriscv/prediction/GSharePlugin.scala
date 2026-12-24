// SPDX-FileCopyrightText: 2023 "Everybody"
//
// SPDX-License-Identifier: MIT

package naxriscv.prediction

import naxriscv.Fetch._
import naxriscv.Frontend
import naxriscv.Global._
import naxriscv.fetch.{AlignerPlugin, FetchPlugin}
import naxriscv.frontend.FrontendPlugin
import naxriscv.interfaces.JumpService
import naxriscv.prediction.Prediction._
import naxriscv.utilities.Plugin
import spinal.core._
import spinal.lib._
import spinal.lib.pipeline.Stageable

class GSharePlugin(var historyWidth : Int,
                   var entries : Int = 0,
                   var memBytes : BigInt = null,
                   var readAt : Int = 0,
                   var counterWidth : Int = 2,
                   var readAsync : Boolean = false) extends Plugin with FetchConditionalPrediction with HistoryUser{

  override def useHistoryAt = readAt
  override def historyWidthUsed = historyWidth
  override def getPredictionAt(stageId: Int) = getService[FetchPlugin].getStage(stageId)(setup.keys.HYBRID_PREDICTION)

  val setup = create early new Area{
    val fetch = getService[FetchPlugin]
    val frontend = getService[FrontendPlugin]
    val branchContext = getService[BranchContextPlugin]
    val aligner = getService[AlignerPlugin]

    fetch.retain()
    frontend.retain()
    branchContext.retain()


    val keys = new AreaRoot {
      val GSHARE_COUNTER = Stageable(Vec.fill(SLICE_COUNT)(UInt(counterWidth bits)))
      val BIMODAL_COUNTER = Stageable(Vec.fill(SLICE_COUNT)(UInt(counterWidth bits)))
      val CHOOSER_COUNTER = Stageable(Vec.fill(SLICE_COUNT)(UInt(counterWidth bits)))
      val HYBRID_PREDICTION = Stageable(Vec.fill(SLICE_COUNT)(Bool()))
    }

    aligner.addLastWordContext(
      keys.GSHARE_COUNTER, keys.BIMODAL_COUNTER, keys.CHOOSER_COUNTER, keys.HYBRID_PREDICTION
    )
    branchContext.dispatchWrite(
      keys.GSHARE_COUNTER, keys.BIMODAL_COUNTER, keys.CHOOSER_COUNTER
    )
  }

  val logic = create late new Area{
    val fetch = getService[FetchPlugin]
    val branchContext = getService[BranchContextPlugin]
    val predictor = getService[DecoderPredictionPlugin]
    val frontend = getService[FrontendPlugin]
    val BRANCH_HISTORY = getService[HistoryPlugin].keys.BRANCH_HISTORY

    var words = entries/SLICE_COUNT
    if(memBytes != null) words = (1 <<(log2Up(memBytes.toInt*8/counterWidth+1)-1)) / SLICE_COUNT
    assert(words != 0)
    assert(isPow2(words))

    val keys = setup.keys

    def hashWidth = log2Up(words)
    def gshareHash(address : UInt, history : Bits) = address(SLICE_RANGE.high + 1, hashWidth bits).reversed ^ U(history).resized

    val mem = new Area{ //TODO bypass read durring write ?
      val counter = Mem.fill(words)(keys.GSHARE_COUNTER)
      val write = counter.writePort
      // Stratix FPGA: explicit configuration-time memory contents (R114).
      counter.initBigInt(List.fill(counter.wordCount)(BigInt(0)))
      // Power-up only; no reset sweep or access-latency change.
    }

    val biasWords = 1024
    def biasHash(address: UInt) = (address >> (SLICE_RANGE.high+1)).resize(log2Up(biasWords))
    // The two tables have identical command addresses/enables; one wide RAM
    // makes shared-row packing explicit without changing the predictor state.
    val hybrid = Mem.fill(biasWords)(Bits((SLICE_COUNT*counterWidth*2) bits))
    hybrid.initBigInt(List.fill(biasWords)(BigInt(0)))
    case class PredictorWrite() extends Bundle {
      val address = UInt(log2Up(biasWords) bits)
      val data = keys.BIMODAL_COUNTER()
    }
    val biasWrite = Flow(PredictorWrite())
    val chooserWrite = Flow(PredictorWrite())
    val packedWrite = hybrid.writePort
    packedWrite.valid := biasWrite.valid
    packedWrite.address := biasWrite.address
    packedWrite.data := chooserWrite.data.asBits ## biasWrite.data.asBits
    val BIAS_HASH = Stageable(UInt(log2Up(biasWords) bits))
    val BIAS_BYPASS = Stageable(cloneOf(biasWrite))
    val CHOOSER_BYPASS = Stageable(cloneOf(chooserWrite))
    val BYPASS = Stageable(cloneOf(mem.write))
    val HASH = Stageable(UInt(hashWidth bits))

    val readCmd = new Area{
      val stage = fetch.getStage(readAt)
      import stage._

      HASH := gshareHash(FETCH_PC, BRANCH_HISTORY)
      stage(BYPASS) := mem.write
      BIAS_HASH := biasHash(FETCH_PC)
      stage(BIAS_BYPASS) := biasWrite
      stage(CHOOSER_BYPASS) := chooserWrite
    }

    val readRsp = new Area{
      val stage = fetch.getStage(readAt+1)
      import stage._

      def readMem[T <: Data](mem : Mem[T], address : UInt = readCmd.stage(HASH)) = readAsync match {
        case false => mem.readSync(address, readCmd.stage.isReady)
        case true  => mem.readAsync(address)
      }
      stage(keys.GSHARE_COUNTER) := readMem(mem.counter)
      when(BYPASS.valid && stage(BYPASS).address === HASH){
        stage(keys.GSHARE_COUNTER) := stage(BYPASS).data
      }

      val packedRead = hybrid.readSync(readCmd.stage(BIAS_HASH), readCmd.stage.isReady)
      stage(keys.BIMODAL_COUNTER).assignFromBits(packedRead(0, SLICE_COUNT*counterWidth bits))
      stage(keys.CHOOSER_COUNTER).assignFromBits(packedRead(SLICE_COUNT*counterWidth, SLICE_COUNT*counterWidth bits))
      when(BIAS_BYPASS.valid && stage(BIAS_BYPASS).address === BIAS_HASH) { stage(keys.BIMODAL_COUNTER) := stage(BIAS_BYPASS).data }
      when(CHOOSER_BYPASS.valid && stage(CHOOSER_BYPASS).address === BIAS_HASH) { stage(keys.CHOOSER_COUNTER) := stage(CHOOSER_BYPASS).data }
      for(i <- 0 until SLICE_COUNT) {
        stage(keys.HYBRID_PREDICTION)(i) := stage(keys.CHOOSER_COUNTER)(i).msb ? stage(keys.BIMODAL_COUNTER)(i).msb | stage(keys.GSHARE_COUNTER)(i).msb
      }
      KeepAttribute(stage(keys.GSHARE_COUNTER))
    }

    val onDecompressed = new Area{
      val stage = frontend.pipeline.decompressed

      for(slotId <- 0 until Frontend.DECODE_COUNT) {
        stage(CONDITIONAL_TAKE_IT, slotId) := stage(keys.HYBRID_PREDICTION, slotId).asBits
      }
    }

    class TrainingBypass(writeValid: Bool, writeAddress: UInt, writeData: Bits) extends Area {
      val valid = Vec.fill(2)(RegInit(False))
      val address = Vec.fill(2)(Reg(cloneOf(writeAddress)))
      val data = Vec.fill(2)(Reg(cloneOf(writeData)))
      val replace = Reg(UInt(1 bits)) init(0)
      when(writeValid) {
        when(valid(0) && address(0) === writeAddress) { data(0) := writeData }
        .elsewhen(valid(1) && address(1) === writeAddress) { data(1) := writeData }
        .otherwise {
          valid(replace) := True
          address(replace) := writeAddress
          data(replace) := writeData
          replace := replace + 1
        }
      }

      def read(hash: UInt, fallback: Bits): Bits = {
        val row = cloneOf(fallback)
        row := fallback
        for(i <- 0 until 2) {
          when(valid(i) && address(i) === hash) { row := data(i) }
        }
        row
      }
    }
    val trainingBypass = new TrainingBypass(mem.write.valid, mem.write.address, mem.write.data.asBits)
    val hybridTrainingBypass = new TrainingBypass(packedWrite.valid, packedWrite.address, packedWrite.data)
    val onLearn = new Area{
      val rawValid = branchContext.learnValid && branchContext.learnRead(IS_BRANCH)
      val rawCtx = branchContext.learnRead(branchContext.keys.BRANCH_FINAL)
      val rawHash = gshareHash(rawCtx.pcOnLastSlice, branchContext.learnRead(BRANCH_HISTORY))
      val rawBiasAddress = biasHash(rawCtx.pcOnLastSlice)
      val rawPredictionCounters = branchContext.learnRead(keys.GSHARE_COUNTER)
      val rawPredictionBias = branchContext.learnRead(keys.BIMODAL_COUNTER)
      val rawPredictionChooser = branchContext.learnRead(keys.CHOOSER_COUNTER)

      // Pipeline 1 cycle after BranchContext async reads + hash to split the
      // 9-level ptr_free -> M20K write-enable path without perturbing bypasses.
      val learnValid = RegNext(rawValid) init(False)
      val taken = RegNext(rawCtx.taken)
      val sliceSel = RegNext(rawCtx.pcOnLastSlice(SLICE_RANGE))
      val hash = RegNext(rawHash)
      val biasAddress = RegNext(rawBiasAddress)
      val predictionCounters = RegNext(rawPredictionCounters)
      val predictionBias = RegNext(rawPredictionBias)
      val predictionChooser = RegNext(rawPredictionChooser)

      // Credit chooser using actual prediction-time directions; freshness only updates base RAM.
      val counters = keys.GSHARE_COUNTER()
      counters.assignFromBits(trainingBypass.read(hash, predictionCounters.asBits))
      val updated = keys.GSHARE_COUNTER()
      val incrValue = taken ? U(1) | U((1 << counterWidth)-1)
      val overflow = False
      for(sliceId <- 0 until SLICE_COUNT){
        updated(sliceId) := counters(sliceId) + incrValue.andMask(sliceSel === sliceId)
        overflow setWhen(taken && counters(sliceId).msb && !updated(sliceId).msb || !taken && !counters(sliceId).msb && updated(sliceId).msb)
      }

      mem.write.valid := learnValid && !overflow
      mem.write.address := hash
      mem.write.data := updated
      val packedCounters = hybridTrainingBypass.read(biasAddress, predictionChooser.asBits ## predictionBias.asBits)
      val biasCounters = keys.BIMODAL_COUNTER()
      val chooserCounters = keys.CHOOSER_COUNTER()
      biasCounters.assignFromBits(packedCounters(0, SLICE_COUNT*counterWidth bits))
      chooserCounters.assignFromBits(packedCounters(SLICE_COUNT*counterWidth, SLICE_COUNT*counterWidth bits))
      val biasUpdated = cloneOf(biasCounters)
      val chooserUpdated = cloneOf(chooserCounters)
      biasUpdated := biasCounters
      chooserUpdated := chooserCounters
      for(i <- 0 until SLICE_COUNT) {
        when(sliceSel === i) {
          when(taken && biasCounters(i) =/= 3) { biasUpdated(i) := biasCounters(i)+1 }
          when(!taken && biasCounters(i) =/= 0) { biasUpdated(i) := biasCounters(i)-1 }
          when(predictionCounters(i).msb =/= predictionBias(i).msb) {
            when(predictionBias(i).msb === taken && chooserCounters(i) =/= 3) { chooserUpdated(i) := chooserCounters(i)+1 }
            when(predictionCounters(i).msb === taken && chooserCounters(i) =/= 0) { chooserUpdated(i) := chooserCounters(i)-1 }
          }
        }
      }
      biasWrite.valid := learnValid
      biasWrite.address := biasAddress
      biasWrite.data := biasUpdated
      chooserWrite.valid := biasWrite.valid
      chooserWrite.address := biasWrite.address
      chooserWrite.data := chooserUpdated
    }

    fetch.release()
    frontend.release()
    branchContext.release()
  }
}
