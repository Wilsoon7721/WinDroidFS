package dev.wilsoon.windroidfs.link

import android.content.Context
import android.os.Build
import android.os.Environment
import android.os.storage.StorageManager

object StorageVolumes {
    private val readableStates = setOf(Environment.MEDIA_MOUNTED, Environment.MEDIA_MOUNTED_READ_ONLY)
    private val unreadableStates = setOf(Environment.MEDIA_UNMOUNTABLE, Environment.MEDIA_NOFS)

    fun extra(context: Context): List<StorageRoot> {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) return emptyList()
        val manager = context.getSystemService(StorageManager::class.java) ?: return emptyList()
        val volumes = manager.storageVolumes.filter { !it.isPrimary }
        val readable = volumes.filter { it.state in readableStates }.mapNotNull { volume ->
            val dir = volume.directory ?: return@mapNotNull null
            StorageRoot(
                id = volume.uuid ?: dir.name,
                label = volume.getDescription(context).orEmpty(),
                removable = volume.isRemovable,
                dir = dir,
            )
        }
        val unreadable = volumes.filter { it.state in unreadableStates }.mapIndexed { index, volume ->
            StorageRoot(
                id = "unreadable-$index",
                label = volume.getDescription(context).orEmpty(),
                removable = volume.isRemovable,
                dir = null,
            )
        }
        return readable + unreadable
    }
}
