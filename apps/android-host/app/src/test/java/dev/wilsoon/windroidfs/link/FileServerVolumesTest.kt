package dev.wilsoon.windroidfs.link

import dev.wilsoon.windroidfs.protocol.WinDroidProto.CreateRequest
import dev.wilsoon.windroidfs.protocol.WinDroidProto.DirectoryRequest
import dev.wilsoon.windroidfs.protocol.WinDroidProto.ErrorCode
import dev.wilsoon.windroidfs.protocol.WinDroidProto.Packet
import dev.wilsoon.windroidfs.protocol.WinDroidProto.StatRequest
import dev.wilsoon.windroidfs.protocol.WinDroidProto.StorageVolumesRequest
import java.io.File
import java.nio.file.Files
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

class FileServerVolumesTest {
    private lateinit var internal: File
    private lateinit var card: File
    private var mounted = true
    private var locked = false
    private lateinit var server: FileServer

    @Before
    fun setUp() {
        internal = Files.createTempDirectory("internal").toFile()
        card = Files.createTempDirectory("card").toFile()
        File(internal, "phone.txt").writeText("phone")
        File(card, "DCIM").mkdirs()
        File(card, "card.txt").writeText("card")
        server = FileServer(
            internal,
            locked = { locked },
            extraVolumes = {
                val unreadable = StorageRoot("unreadable-0", "USB storage 1", true, null)
                if (mounted) listOf(StorageRoot("1234-ABCD", "SD card", true, card), unreadable) else listOf(unreadable)
            },
        )
    }

    @After
    fun tearDown() {
        internal.deleteRecursively()
        card.deleteRecursively()
    }

    private fun send(volume: String, build: Packet.Builder.() -> Unit) =
        server.handle(Packet.newBuilder().setRequestId(1).setVolumeId(volume).apply(build).build())

    private fun list(volume: String, path: String) =
        send(volume) { setDirRequest(DirectoryRequest.newBuilder().setPath(path)) }.dirResponse

    private fun stat(volume: String, path: String) =
        send(volume) { setStatRequest(StatRequest.newBuilder().setPath(path)) }.statResponse

    @Test
    fun listsTheExtraVolumes() {
        val volumes = send("") { setStorageRequest(StorageVolumesRequest.getDefaultInstance()) }
            .storageResponse.volumesList
        assertEquals(listOf("1234-ABCD", "unreadable-0"), volumes.map { it.id })
        assertEquals("SD card", volumes[0].label)
        assertTrue(volumes[0].removable)
        assertFalse(volumes[0].unreadable)
        assertEquals("USB storage 1", volumes[1].label)
        assertTrue(volumes[1].unreadable)
    }

    @Test
    fun anUnreadableVolumeServesNothing() {
        send("") { setStorageRequest(StorageVolumesRequest.getDefaultInstance()) }
        assertEquals(ErrorCode.NOT_FOUND, list("unreadable-0", "/").errorCode)
    }

    @Test
    fun eachVolumeHasItsOwnRoot() {
        assertEquals(listOf("phone.txt"), list("", "/").filesList.map { it.name })
        assertEquals(setOf("DCIM", "card.txt"), list("1234-ABCD", "/").filesList.map { it.name }.toSet())
        assertEquals(ErrorCode.NOT_FOUND, stat("1234-ABCD", "/phone.txt").errorCode)
    }

    @Test
    fun nothingEscapesTheCard() {
        val escape = "/../${internal.name}/phone.txt"
        assertFalse(stat("1234-ABCD", escape).success)
        assertEquals(ErrorCode.ACCESS_DENIED, stat("1234-ABCD", escape).errorCode)
    }

    @Test
    fun writesLandOnTheCard() {
        val reply = send("1234-ABCD") {
            setCreateRequest(CreateRequest.newBuilder().setPath("/DCIM/new.jpg"))
        }.opResponse
        assertTrue(reply.success)
        assertTrue(File(card, "DCIM/new.jpg").exists())
        assertFalse(File(internal, "DCIM/new.jpg").exists())
    }

    @Test
    fun aRemovedCardIsNotFound() {
        assertTrue(list("1234-ABCD", "/").success)
        mounted = false
        send("") { setStorageRequest(StorageVolumesRequest.getDefaultInstance()) }
        assertEquals(ErrorCode.NOT_FOUND, list("1234-ABCD", "/").errorCode)
        assertEquals(ErrorCode.NOT_FOUND, list("missing", "/").errorCode)
    }

    @Test
    fun lockedRefusesTheCardToo() {
        locked = true
        assertEquals(ErrorCode.ACCESS_DENIED, list("1234-ABCD", "/").errorCode)
    }
}
